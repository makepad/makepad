#![forbid(unsafe_code)]

use crate::{compute_layout, LayoutInputNode, LayoutNodeId, MarkerInput, PaintableTree};
use makepad_web_css::{BgPicture, ComputedStyle, Display, LengthOrAuto, Overflow, PropId};
use makepad_web_types::{Color, FixedTextMeasurer, ImageHandle, PictureRef, Size};

fn block() -> ComputedStyle {
    ComputedStyle::default().anonymous_block()
}

fn extra(style: &mut ComputedStyle, id: PropId, value: &str) {
    style.box_style.ext.get_or_insert_with(Default::default).set_extra(id, Some(value.into()));
}

fn layout(root: &LayoutInputNode) -> PaintableTree {
    compute_layout(root, Size::new(300., 200.), &mut FixedTextMeasurer)
}

#[test]
fn bfc_marker_image_populates_paint_node_marker_image() {
    let picture = PictureRef::Image(ImageHandle(7));
    let mut list = block();
    list.box_style.display = Display::ListItem;
    list.box_style.ext.get_or_insert_with(Default::default).marker_picture =
        Some(BgPicture { picture, natural: Size::new(9., 7.) });
    let gap = list.inherited.font().size_px * 0.4;
    let mut li = LayoutInputNode::element(1, "li", list, vec![LayoutInputNode::text(2, "text")]);
    if let LayoutInputNode::Element { marker, .. } = &mut li {
        *marker = Some(Box::new(MarkerInput { text: "*".into(), style: None, from_content: false }));
    }
    let tree = layout(&LayoutInputNode::element(0, "ol", block(), vec![li]));
    let item = tree.find(LayoutNodeId(1)).unwrap();
    let (image, rect) = item.marker_image().unwrap();
    assert_eq!(image, picture);
    assert_eq!((rect.width, rect.height), (9., 7.));
    assert!((rect.right() + gap - item.border_box.x).abs() < 0.001);
    assert_eq!(rect.bottom(), item.lines[0].baseline);
    assert!(item.marker().is_none());
}

#[test]
fn body_overflow_propagation_stops_at_contain_paint() {
    let mut body = block();
    body.box_style.overflow_y = Overflow::Hidden;
    body.box_style.paint_mut().background_color = Color::BLACK;
    for (on_root, containment, propagates) in [(false, "", true), (true, "paint", false),
        (false, "paint", false), (true, "layout", false), (false, "layout", false)] {
        let (mut html, mut child) = (block(), body.clone());
        extra(if on_root { &mut html } else { &mut child }, PropId::Contain, containment);
        let root = LayoutInputNode::element(0, "html", html, vec![LayoutInputNode::element(1, "body", child, vec![])]);
        assert_eq!(crate::propagated_body(&root), propagates.then_some(LayoutNodeId(1)));
        let tree = layout(&root);
        assert_eq!(tree.canvas_background_node, propagates.then_some(1));
        assert_eq!(tree.body_overflow, propagates.then_some((Overflow::Visible, Overflow::Hidden)));
    }
    for display in [Display::None, Display::Contents] {
        let mut hidden = block();
        hidden.box_style.display = display;
        let root = LayoutInputNode::element(0, "html", block(), vec![LayoutInputNode::element(1, "body", hidden, vec![]),
            LayoutInputNode::element(2, "body", body.clone(), vec![])]);
        assert_eq!(crate::propagated_body(&root), None);
        assert_eq!(layout(&root).canvas_background_node, None);
    }
}

#[test]
fn margin_trim_records_trimmed_margins_and_stops_at_max_height() {
    let mut root = block();
    extra(&mut root, PropId::MarginTrim, "block");
    let mut child = block();
    child.box_style.margin.top = LengthOrAuto::px(-6.);
    child.box_style.margin.bottom = LengthOrAuto::px(12.);
    child.box_style.height = LengthOrAuto::px(30.);
    for max in [None, Some(20.)] {
        let mut parent = block();
        if let Some(max) = max { parent.box_style.limits_mut().max_height = LengthOrAuto::px(max) }
        let wrapper = LayoutInputNode::element(1, "div", parent,
            vec![LayoutInputNode::element(2, "div", child.clone(), vec![])]);
        let tree = layout(&LayoutInputNode::element(0, "div", root.clone(), vec![wrapper]));
        let leaf = tree.find(LayoutNodeId(2)).unwrap();
        assert_eq!(leaf.trimmed_margins().top, -6.);
        assert_eq!(leaf.trimmed_margins().bottom, if max.is_none() { 12. } else { 0. });
        assert_eq!(tree.border_box(LayoutNodeId(1)).unwrap().height, max.unwrap_or(30.));
    }
}

use makepad_web_css::{Clear, Float, LengthPercentage, Position};
use makepad_web_types::Rect;

fn element(id: u32, style: ComputedStyle, children: Vec<LayoutInputNode>) -> LayoutInputNode {
    LayoutInputNode::element(id, "div", style, children)
}
fn sized(width: f32, height: f32) -> ComputedStyle {
    let mut s = block();
    s.box_style.width = LengthOrAuto::px(width);
    s.box_style.height = LengthOrAuto::px(height);
    s
}
fn columns(width: f32, height: Option<f32>, gap: f32) -> ComputedStyle {
    let mut s = block();
    s.box_style.width = LengthOrAuto::px(width);
    if let Some(h) = height { s.box_style.height = LengthOrAuto::px(h); }
    extra(&mut s,PropId::ColumnCount,"2");
    extra(&mut s,PropId::ColumnFill,"auto");
    s.box_style.limits_mut().column_gap = LengthPercentage::Px(gap);
    s.box_style.limits_mut().column_gap_normal = false;
    s
}
fn writing(s: &mut ComputedStyle, mode: &str) {
    let ext = std::sync::Arc::make_mut(&mut s.inherited).ext.get_or_insert_with(Default::default);
    std::sync::Arc::make_mut(ext).set_extra(PropId::WritingMode,Some(mode.into()));
}

#[test]
fn multicol_column_count_width_gap_and_column_rules_geometry() {
    let mut s = columns(220.,Some(40.),20.);
    extra(&mut s,PropId::ColumnWidth,"75px");
    extra(&mut s,PropId::ColumnCount,"4");
    extra(&mut s,PropId::ColumnRuleStyle,"solid");
    extra(&mut s,PropId::ColumnRuleWidth,"4px");
    s.box_style.padding.left = LengthPercentage::Px(7.);
    let tree = layout(&element(0,s,vec![element(1,sized(100.,120.),vec![])]));
    let root = tree.root().unwrap();
    assert_eq!(root.column_boxes(), [7.,127.,247.].map(|x| Rect::new(x,0.,100.,40.)));
    assert_eq!(root.column_rules().iter().map(|r| r.rect).collect::<Vec<_>>(),
        [Rect::new(115.,0.,4.,40.),Rect::new(235.,0.,4.,40.)]);
    // Columns that balance short of a sized box still rule it to its end.
    let mut s = columns(100.,Some(100.),0.);
    extra(&mut s,PropId::ColumnFill,"balance");
    extra(&mut s,PropId::ColumnRuleStyle,"solid");
    extra(&mut s,PropId::ColumnRuleWidth,"4px");
    let tree = layout(&element(0,s,vec![element(1,sized(10.,80.),vec![])]));
    let root = tree.root().unwrap();
    assert_eq!(root.column_boxes(), [0.,50.].map(|x| Rect::new(x,0.,50.,40.)));
    assert_eq!(root.column_rules().iter().map(|r| r.rect).collect::<Vec<_>>(), [Rect::new(48.,0.,4.,100.)]);
}

#[test]
fn multicol_aligns_balanced_rows_and_spanners_as_one_subject() {
    for (align, y) in [("space-between",0.), ("safe center",30.), ("space-evenly",30.), ("end",60.)] {
        let mut s = columns(100.,Some(90.),0.);
        extra(&mut s,PropId::ColumnFill,"balance");
        extra(&mut s,PropId::AlignContent,align);
        extra(&mut s,PropId::ColumnRuleStyle,"solid");
        extra(&mut s,PropId::ColumnRuleWidth,"2px");
        let mut span = sized(100.,10.);
        extra(&mut span,PropId::ColumnSpan,"all");
        let tree = layout(&element(0,s,vec![element(1,sized(50.,20.),vec![]),
            element(2,span,vec![]),element(3,sized(50.,20.),vec![])]));
        let root = tree.root().unwrap();
        assert_eq!(root.column_boxes()[0].y,y,"{align}");
        assert_eq!(tree.border_box(LayoutNodeId(2)).unwrap().y,y+10.);
        assert_eq!(root.column_boxes()[2].y,y+20.);
        assert_eq!(root.column_rules()[1].rect,Rect::new(49.,y+20.,2.,70.-y));
    }
}

#[test]
fn multicol_column_span_all_splits_rows_and_trims_margins() {
    let mut s = columns(100.,None,0.);
    extra(&mut s,PropId::MarginTrim,"block");
    let mut span = block();
    extra(&mut span,PropId::ColumnSpan,"all");
    span.box_style.height = LengthOrAuto::px(10.);
    span.box_style.margin.top = LengthOrAuto::px(5.);
    span.box_style.margin.bottom = LengthOrAuto::px(7.);
    let tree = layout(&element(0,s,vec![element(1,span.clone(),vec![]),
        element(2,sized(50.,40.),vec![]),element(3,span,vec![])]));
    assert_eq!(tree.root().unwrap().border_box.height,52.);
    let a = tree.find(LayoutNodeId(1)).unwrap();
    let z = tree.find(LayoutNodeId(3)).unwrap();
    assert_eq!(a.trimmed_margins().top,5.);
    assert_eq!(a.trimmed_margins().bottom,0.);
    assert_eq!(z.trimmed_margins().bottom,7.);
    assert_eq!(z.border_box,Rect::new(0.,42.,100.,10.));
    assert_eq!(tree.root().unwrap().column_boxes(), [Rect::new(0.,17.,50.,20.),Rect::new(50.,17.,50.,20.)]);
}

#[test]
fn wrapping_spanners_fit_the_remaining_row_or_move_to_the_next() {
    let mut col = columns(100., None, 0.);
    extra(&mut col, PropId::ColumnHeight, "20px");
    extra(&mut col, PropId::ColumnFill, "balance");
    col.box_style.limits_mut().row_gap = LengthPercentage::Px(10.);
    let span = |id, height| {
        let mut s = sized(100., height);
        extra(&mut s, PropId::ColumnSpan, "all");
        element(id, s, vec![])
    };
    let tree = layout(&element(0, col, vec![element(1, sized(50., 20.), vec![]),
        span(2, 5.), span(3, 25.), element(4, sized(50., 20.), vec![])]));
    assert_eq!([2, 3, 4].map(|id| tree.border_box(LayoutNodeId(id)).unwrap().y), [10., 30., 60.]);
}

#[test]
fn forced_breaks_leave_unused_space_below_balanced_wrap_rows() {
    let mut col = columns(100., None, 0.);
    extra(&mut col, PropId::ColumnHeight, "20px");
    extra(&mut col, PropId::ColumnFill, "balance");
    col.box_style.limits_mut().row_gap = LengthPercentage::Px(5.);
    let mut child = sized(50., 3.);
    extra(&mut child, PropId::BreakBefore, "column");
    let items = (2..=5).map(|id| element(id, child.clone(), vec![])).collect();
    let tree = layout(&element(0, col, vec![element(1, block(), items)]));
    let pieces: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(1)))
        .map(|n| (n.border_box.y, n.border_box.height)).collect();
    assert_eq!(pieces, [(0., 3.), (0., 3.), (25., 3.), (25., 3.)]);
    assert_eq!(tree.root().unwrap().border_box.height, 45.);
}

#[test]
fn multicol_fill_auto_fills_sequentially_up_to_max_height() {
    // Four 30px children in a 2-column `column-fill: auto` container with an automatic height:
    // `max-height` caps a sequential fill; without one the columns balance.
    for (max, height, fourth) in [(Some(90.),90.,(50.,0.)), (Some(200.),120.,(0.,90.)), (None,60.,(50.,30.))] {
        let mut s = columns(100.,None,0.);
        if let Some(m) = max { s.box_style.limits_mut().max_height = LengthOrAuto::px(m); }
        let tree = layout(&element(0,s,(1..=4).map(|i| element(i,sized(50.,30.),vec![])).collect()));
        assert_eq!(tree.root().unwrap().border_box.height,height,"{max:?}");
        let r = tree.border_box(LayoutNodeId(4)).unwrap();
        assert_eq!((r.x,r.y),fourth,"{max:?}");
    }
}

#[test]
fn multicol_balance_binary_search_converges_and_clears_floats() {
    let mut f = sized(10.,60.);
    f.box_style.float = Float::Left;
    let mut clear = sized(20.,20.);
    clear.box_style.clear = Clear::Both;
    let tree = layout(&element(0,columns(100.,None,0.),vec![element(1,f,vec![]),element(2,clear,vec![])]));
    assert_eq!(tree.root().unwrap().border_box.height,40.);
    assert_eq!(tree.border_box(LayoutNodeId(2)),Some(Rect::new(50.,20.,20.,20.)));
    assert_eq!(tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(1))).count(),2);
}

#[test]
fn multicol_abspos_and_static_pos_in_vertical_writing_modes() {
    for mode in ["vertical-lr","vertical-rl"] {
        let mut s = columns(40.,Some(100.),0.);
        writing(&mut s,mode);
        s.box_style.position = Position::Relative;
        let mut a = sized(60.,50.);
        writing(&mut a,mode);
        let mut abs = sized(5.,5.);
        writing(&mut abs,mode);
        abs.box_style.position = Position::Absolute;
        let tree = layout(&element(0,s,vec![element(1,a,vec![]),element(2,abs,vec![])]));
        let x = if mode == "vertical-lr" { 0. } else { 300. - 40. };
        assert_eq!(tree.root().unwrap().column_boxes(),[Rect::new(x,0.,40.,50.),Rect::new(x,50.,40.,50.)],"{mode}");
        let rect = tree.border_box(LayoutNodeId(2)).unwrap();
        assert_eq!(rect,Rect::new(x + if mode == "vertical-lr" {20.} else {15.},50.,5.,5.),"{mode}");
    }
}

#[test]
fn multicol_line_clamp_discard_and_slice_fragment_indices() {
    let mut s = columns(100.,Some(30.),0.);
    extra(&mut s,PropId::Continue,"discard");
    let mut c = block();
    c.box_style.border_width.top = 2.;
    c.box_style.border_width.bottom = 2.;
    c.box_style.paint_mut().border_style = [makepad_web_types::BorderStyle::Solid;4];
    let tree = layout(&element(0,s,vec![element(1,c,vec![element(2,sized(50.,90.),vec![])])]));
    let slices: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(1))).collect();
    assert_eq!(slices.len(),2);
    for (i,n) in slices.iter().enumerate() {
        assert_eq!((n.fragment_index,n.fragment_count),(i as u16,2));
        assert_eq!(n.border_box,Rect::new(50.*i as f32,0.,50.,30.));
        assert!(n.children.iter().any(|&j| tree.nodes[j].id == Some(LayoutNodeId(2))));
    }
    assert_eq!(slices[0].style.box_style.border_width.bottom,0.);
    assert_eq!(slices[1].style.box_style.border_width.top,0.);
}

#[path = "multicol_abspos_tests.rs"]
mod abspos;

#[test]
fn consecutive_spanners_collapse_margins_and_respect_margin_trim() {
    let mut container = columns(100., None, 0.);
    extra(&mut container, PropId::MarginTrim, "block");
    let mut span = sized(100., 20.);
    extra(&mut span, PropId::ColumnSpan, "all");
    span.box_style.margin.top = LengthOrAuto::px(20.);
    span.box_style.margin.bottom = LengthOrAuto::px(20.);
    let mut abs = sized(0., 0.);
    abs.box_style.position = Position::Absolute;
    let kids = vec![
        element(4, abs.clone(), vec![]), element(1, span.clone(), vec![]),
        element(2, span.clone(), vec![]), element(3, span, vec![]), element(5, abs, vec![]),
    ];
    let tree = layout(&element(0, container, kids));
    assert_eq!(tree.root().unwrap().border_box.height, 100.);
    assert_eq!([1, 2, 3].map(|id| tree.border_box(LayoutNodeId(id)).unwrap().y), [0., 40., 80.]);
    assert_eq!(tree.find(LayoutNodeId(1)).unwrap().trimmed_margins().top, 20.);
    assert_eq!(tree.find(LayoutNodeId(3)).unwrap().trimmed_margins().bottom, 20.);
}

#[test]
fn scroll_extent_stitches_columns_including_overflow_only_continuations() {
    for mode in ["horizontal-tb", "vertical-lr", "vertical-rl"] {
        let vertical = mode != "horizontal-tb";
        let mut container = columns(150., Some(150.), 10.);
        let mut child = sized(40., 40.);
        let mut content = if vertical { sized(120., 40.) } else { sized(40., 120.) };
        for style in [&mut container, &mut child, &mut content] { writing(style, mode); }
        extra(&mut container, PropId::ColumnCount, "3");
        extra(&mut container, PropId::ColumnFill, "balance");
        let tree = layout(&element(0, container, vec![element(1, child, vec![element(2, content, vec![])])]));
        let expected = if vertical { Size::new(120., 40.) } else { Size::new(40., 120.) };
        assert_eq!(tree.find(LayoutNodeId(2)).unwrap().border_box.width, 40., "{mode}");
        assert_eq!(tree.find(LayoutNodeId(2)).unwrap().border_box.height, 40., "{mode}");
        for id in [1, 2] {
            assert_eq!(tree.find(LayoutNodeId(id)).unwrap().scroll_size(), expected, "{mode} {id}");
        }
    }
}

#[test]
fn overflow_clip_child_fragments_across_columns() {
    let mut clipped = sized(50., 70.);
    clipped.box_style.overflow_x = Overflow::Clip;
    clipped.box_style.overflow_y = Overflow::Clip;
    let tree = layout(&element(0, columns(100., Some(50.), 0.), vec![element(1, clipped, vec![])]));
    let rects: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(1))).map(|n| n.border_box).collect();
    assert_eq!(rects, [Rect::new(0., 0., 50., 50.), Rect::new(50., 0., 50., 20.)]);
}

#[test]
fn vertical_spanner_transposes_lines_for_baselines() {
    for mode in ["vertical-lr", "vertical-rl"] {
        let mut container = columns(100., Some(200.), 0.);
        writing(&mut container, mode);
        let mut span = block();
        writing(&mut span, mode);
        std::sync::Arc::make_mut(&mut span.inherited).line_height = makepad_web_css::LineHeight::Px(20.);
        extra(&mut span, PropId::ColumnSpan, "all");
        let kids = vec![LayoutInputNode::text(2, "one"),
            LayoutInputNode::element(3, "br", ComputedStyle::default(), vec![]), LayoutInputNode::text(4, "two")];
        let input = element(0, container.clone(), vec![element(1, span.clone(), kids)]);
        let b = crate::box_tree::build_box_tree(&input).unwrap();
        let mut ctx = crate::bfc::Ctx { measurer: &mut FixedTextMeasurer, viewport: Size::new(300., 200.),
            clamp: Default::default(), orthogonal_limit: None, frame: None, counter: Default::default(), fonts: Default::default(), named_scopes: Default::default() };
        let row = crate::multicol::layout_rows(&mut ctx, &b, 200., None, None);
        assert_eq!((row.inner.first_baseline, row.inner.last_baseline), (Some(10.), Some(30.)), "{mode}");

        let mut child = sized(20., 60.);
        writing(&mut child, mode);
        child.box_style.margin.left = LengthOrAuto::px(4.);
        child.box_style.margin.right = LengthOrAuto::px(6.);
        let tree = layout(&element(0, container, vec![element(1, span, vec![element(2, child, vec![])])]));
        assert_eq!(tree.border_box(LayoutNodeId(1)).unwrap().width, 30., "{mode} spanner contains its child's margins");
    }
}

#[test]
fn orphans_count_from_the_last_column_break() {
    let mut col = columns(150., Some(80.), 0.);
    extra(&mut col, PropId::ColumnCount, "3");
    let inherited = std::sync::Arc::make_mut(&mut col.inherited);
    inherited.line_height = makepad_web_css::LineHeight::Px(20.);
    inherited.white_space = makepad_web_css::WhiteSpace::Pre;
    let ext = std::sync::Arc::make_mut(inherited.ext.get_or_insert_with(Default::default));
    ext.set_extra(PropId::Orphans, Some("3".into()));
    ext.set_extra(PropId::Widows, Some("3".into()));
    let tree = layout(&element(0, col, vec![LayoutInputNode::text(1, "1\n2\n3\n4\n5\n6\n7\n8\n9")]));
    let counts: Vec<_> = tree.nodes.iter().filter(|n| !n.lines.is_empty()).map(|n| n.lines.len()).collect();
    assert_eq!(counts, [4, 3, 2]);
}

#[test]
fn continue_discard_ignores_widows_and_caps_balanced_height_at_forced_breaks() {
    let mut col = columns(150., Some(40.), 0.);
    extra(&mut col, PropId::ColumnCount, "3");
    extra(&mut col, PropId::Continue, "discard");
    let inherited = std::sync::Arc::make_mut(&mut col.inherited);
    inherited.line_height = makepad_web_css::LineHeight::Px(20.);
    inherited.white_space = makepad_web_css::WhiteSpace::Pre;
    let tree = layout(&element(0, col.clone(), vec![LayoutInputNode::text(1, "1\n2\n3\n4\n5\n6\n7")]));
    let text: String = tree.nodes.iter().flat_map(|node| &node.lines).flat_map(|line| &line.items)
        .filter_map(|item| match item { crate::LineItem::Text(t) => Some(t.text.as_str()), _ => None }).collect();
    assert_eq!(text, "123456");
    col.box_style.height = LengthOrAuto::Auto;
    extra(&mut col, PropId::ColumnFill, "balance");
    let mut row = sized(50., 20.);
    extra(&mut row, PropId::BreakAfter, "column");
    let mut kids: Vec<_> = (1..=4).map(|id| element(id, row.clone(), vec![])).collect();
    let mut span = sized(150., 20.);
    extra(&mut span, PropId::ColumnSpan, "all");
    kids.push(element(5, span, vec![]));
    let tree = layout(&element(0, col, kids));
    assert_eq!(tree.root().unwrap().border_box.height, 20.);
    assert_eq!(tree.root().unwrap().column_boxes().len(), 3);
    assert!(tree.find(LayoutNodeId(3)).is_some());
    assert!(tree.find(LayoutNodeId(4)).is_none() && tree.find(LayoutNodeId(5)).is_none());
}

#[test]
fn definite_height_multicol_max_content_uses_column_width() {
    let mut col = columns(900., Some(80.), 0.);
    col.box_style.width = LengthOrAuto::Auto;
    col.box_style.limits_mut().max_width = LengthOrAuto::MaxContent;
    extra(&mut col, PropId::ColumnCount, "3");
    extra(&mut col, PropId::ColumnWidth, "160px");
    let input = element(0, col, vec![LayoutInputNode::text(1, "short")]);
    let tree = compute_layout(&input, Size::new(900., 200.), &mut FixedTextMeasurer);
    assert_eq!(tree.root().unwrap().border_box.width, 480.);
}

#[test]
fn normal_column_gap_is_one_em() {
    let mut col = sized(220., 20.);
    std::sync::Arc::make_mut(&mut col.inherited).font_size = 20.;
    extra(&mut col, PropId::ColumnCount, "2");
    let kids = || vec![element(1, sized(10., 20.), vec![]), element(2, sized(10., 20.), vec![])];
    let normal = layout(&element(0, col.clone(), kids()));
    assert_eq!(normal.root().unwrap().column_boxes(), [0.,120.].map(|x| Rect::new(x,0.,100.,20.)));
    let mut zero = col.clone();
    zero.box_style.limits_mut().column_gap = LengthPercentage::Px(0.);
    zero.box_style.limits_mut().column_gap_normal = false;
    let zero = layout(&element(0, zero, kids()));
    assert_eq!(zero.root().unwrap().column_boxes(), [0.,110.].map(|x| Rect::new(x,0.,110.,20.)));
    use makepad_web_css::{TrackBreadth, TrackEntry, TrackSize};
    col.box_style.display = Display::Grid;
    col.box_style.grid_mut().grid_template_columns = vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Fr(1.))); 2];
    let grid = layout(&element(0, col, kids()));
    assert_eq!(grid.border_box(LayoutNodeId(2)).unwrap().x, 110., "normal grid gap is zero");
}

#[test]
fn fieldset_multicol_content_uses_definite_height() {
    let mut style = columns(300., Some(100.), 0.);
    extra(&mut style, PropId::ColumnCount, "3");
    let fieldset = LayoutInputNode::element(1, "fieldset", style, vec![element(2, sized(40., 450.), vec![])]);
    let tree = layout(&fieldset);
    let columns = tree.nodes.iter().find(|n| n.id.is_none() && !n.column_boxes().is_empty()).unwrap().column_boxes();
    assert_eq!(columns.len(), 5);
    assert!(columns.iter().all(|rect| rect.height == 100.));
}

#[test]
fn a_negative_margin_after_a_break_draws_above_its_own_column() {
    let mut multicol = columns(100., Some(100.), 0.);
    extra(&mut multicol, PropId::ColumnCount, "5");
    let mut flex = block();
    flex.box_style.display = Display::Flex;
    flex.box_style.flex_wrap = makepad_web_css::FlexWrap::Wrap;
    let items = (2..7).map(|id| {
        let mut item = sized(20., 100.);
        item.box_style.margin.top = LengthOrAuto::px(-100.);
        extra(&mut item, PropId::BreakBefore, "column");
        element(id, item, vec![])
    }).collect();
    let tree = layout(&element(0, multicol, vec![element(1, flex, items)]));
    let origin = |id| tree.border_box(LayoutNodeId(id)).map(|r| (r.x, r.y)).unwrap();
    assert_eq!([2, 3, 4, 5, 6].map(origin), [0., 20., 40., 60., 80.].map(|x| (x, -100.)));
}

fn anchor_target(id: u32) -> LayoutInputNode {
    let mut style = block();
    style.box_style.position = Position::Absolute;
    extra(&mut style, PropId::PositionAnchor, "--a");
    extra(&mut style, PropId::PositionArea, "span-all");
    extra(&mut style, PropId::AlignSelf, "anchor-center");
    extra(&mut style, PropId::JustifySelf, "anchor-center");
    style.box_style.width = LengthOrAuto::px(10.);
    style.box_style.height = LengthOrAuto::px(10.);
    element(id, style, vec![])
}

/// An anchor 150px into 100px columns: its box is the union of two fragments
/// for a box outside the columns, the unfragmented flow for a box inside them.
#[test]
fn anchors_in_columns_resolve_inside_and_outside_the_row() {
    let mut anchor = sized(20., 100.);
    extra(&mut anchor, PropId::AnchorName, "--a");
    let mut relative = block();
    relative.box_style.position = Position::Relative;
    let flow = |inside: Vec<LayoutInputNode>, outside: Vec<LayoutInputNode>| {
        let mut wrapper = relative.clone();
        if inside.is_empty() { wrapper.box_style.position = Position::Static }
        let mut children = vec![element(3, sized(20., 50.), vec![]), element(4, anchor.clone(), vec![])];
        children.extend(inside);
        let mut root = vec![element(1, columns(100., Some(100.), 0.), vec![element(2, wrapper, children)])];
        root.extend(outside);
        layout(&element(0, relative.clone(), root))
    };
    // Fragments: x 0..20, y 50..100 and x 50..70, y 0..50.
    let tree = flow(vec![], vec![anchor_target(5)]);
    assert_eq!(tree.border_box(LayoutNodeId(5)).unwrap(), Rect::new(30., 45., 10., 10.));
    // In the flow the anchor is x 0..20, y 50..150, centred at y 100: column two's start.
    let tree = flow(vec![anchor_target(5)], vec![]);
    let inside = tree.border_box(LayoutNodeId(5)).unwrap();
    assert_eq!((inside.x, inside.y), (5., 95.));
}

#[test]
fn a_fragmented_snap_target_snaps_as_the_box_around_its_fragments() {
    let mut scroller = columns(100., Some(100.), 0.);
    (scroller.box_style.overflow_x, scroller.box_style.overflow_y) = (Overflow::Hidden, Overflow::Hidden);
    extra(&mut scroller, PropId::ScrollSnapType, "x mandatory");
    let mut target = sized(20., 100.);
    extra(&mut target, PropId::ScrollSnapAlign, "end");
    let tree = layout(&element(0, block(), vec![element(1, scroller, vec![
        element(2, sized(20., 250.), vec![]), element(3, target, vec![]), element(4, sized(20., 200.), vec![]),
    ])]));
    let watch = tree.scroll_watch();
    // The target runs from the third 50px column into the fourth: its end is at x 200.
    assert_eq!(tree.snap_offset(&watch, Some(LayoutNodeId(1)), None).unwrap().x, 70.);
}

#[test]
fn an_absolute_table_is_given_no_more_than_its_containing_block() {
    let mut cb = sized(100., 100.);
    cb.box_style.position = Position::Relative;
    let mut table = block();
    table.box_style.display = Display::Table;
    table.box_style.position = Position::Absolute;
    std::sync::Arc::make_mut(&mut table.box_style.pos).inset.left = LengthOrAuto::px(-100.);
    let cell = { let mut s = block(); s.box_style.display = Display::TableCell; s };
    let text = LayoutInputNode::text(4, "X X X X X X X X X X X X X X X X X X X X X X X X");
    let tree = layout(&element(0, cb, vec![element(1, table, vec![element(2, cell, vec![text])])]));
    assert_eq!(tree.border_box(LayoutNodeId(1)).unwrap().width, 100.);
}

#[test]
fn a_pushed_float_leaves_its_room_to_what_follows() {
    let solid = |height| { let mut s = sized(100., height); s.box_style.display = Display::FlowRoot; s };
    let mut float = sized(100., 100.);
    float.box_style.float = makepad_web_css::Float::Left;
    extra(&mut float, PropId::BreakInside, "avoid");
    let mut outer = columns(400., Some(100.), 0.);
    extra(&mut outer, PropId::ColumnCount, "4");
    let tree = layout(&element(0, block(), vec![element(1, outer, vec![
        element(2, sized(100., 70.), vec![]), element(3, float, vec![]), element(4, solid(230.), vec![]),
    ])]));
    let at = |id| { let r = tree.border_box(LayoutNodeId(id)).unwrap(); (r.x, r.y, r.width, r.height) };
    assert_eq!(at(3), (100., 0., 100., 100.), "the float does not fit column one");
    let fragments: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(4)))
        .map(|n| (n.border_box.x, n.border_box.height)).collect();
    assert_eq!(fragments, [(0., 30.), (100., 100.), (200., 100.), (300., 100.)],
        "the box starts beside no float, passes the float's column and goes on");
}

/// Out-of-flow content ends in the column it reaches: a fixed box whose static position
/// is its bottom edge does not take one more column.
#[test]
fn a_static_position_at_the_end_of_out_of_flow_columns_stays_in_the_last_one() {
    let mut relative = block();
    relative.box_style.position = Position::Relative;
    let mut absolute = sized(10., 400.);
    absolute.box_style.position = Position::Absolute;
    let mut fixed = sized(10., 10.);
    fixed.box_style.position = Position::Fixed;
    let tree = layout(&element(0, block(), vec![element(1, columns(50., Some(100.), 0.), vec![
        element(2, relative, vec![element(3, sized(10., 400.), vec![]), element(4, absolute, vec![
            element(5, sized(10., 400.), vec![]), element(6, fixed, vec![]),
        ])]),
    ])]));
    let at = tree.border_box(LayoutNodeId(6)).unwrap();
    assert_eq!((at.x, at.y), (175., 100.));
}

/// Rows `column-height` tall inside an outer multicol: one that does not fit the outer
/// column moves to the next and drops the gap; a taller one goes on through outer columns.
#[test]
fn nested_column_height_rows_follow_the_outer_columns() {
    let fragments = |row: &str, gap: f32, content: f32| {
        let mut inner = block();
        extra(&mut inner, PropId::ColumnCount, "2");
        extra(&mut inner, PropId::ColumnFill, "auto");
        extra(&mut inner, PropId::ColumnHeight, row);
        inner.box_style.limits_mut().column_gap = LengthPercentage::Px(0.);
        inner.box_style.limits_mut().column_gap_normal = false;
        inner.box_style.limits_mut().row_gap = LengthPercentage::Px(gap);
        let tree = layout(&element(0, columns(100., Some(100.), 0.), vec![element(1, inner, vec![
            element(2, sized(10., content), vec![]),
        ])]));
        tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(2)) && n.border_box.height > 0.)
            .map(|n| (n.border_box.x, n.border_box.y, n.border_box.height)).collect::<Vec<_>>()
    };
    // Rows at 0, 35 and 70; the fourth would cross 100 and starts the next outer column.
    assert_eq!(fragments("25px", 10., 160.),
        [(0., 0., 25.), (25., 0., 25.), (0., 35., 25.), (25., 35., 25.), (0., 70., 25.), (25., 70., 25.), (50., 0., 10.)]);
    // Both columns of a 150px row go on into the second outer column.
    assert_eq!(fragments("150px", 0., 300.),
        [(0., 0., 100.), (25., 0., 100.), (50., 0., 50.), (75., 0., 50.)]);
}

#[test]
fn column_flex_content_can_grow_across_a_break_in_an_auto_height_container() {
    let mut flex = block();
    flex.box_style.display = Display::Flex;
    flex.box_style.flex_direction = makepad_web_css::FlexDirection::Column;
    for (basis, height, expected) in [
        (LengthOrAuto::Content, LengthOrAuto::px(10.), vec![100., 100.]),
        (LengthOrAuto::px(10.), LengthOrAuto::Auto, vec![100., 100.]),
        (LengthOrAuto::px(10.), LengthOrAuto::px(10.), vec![10.]),
    ] {
        let mut item = block();
        item.box_style.height = height;
        item.box_style.limits_mut().flex_basis = basis;
        item.box_style.limits_mut().min_height = LengthOrAuto::px(10.);
        let child = |id, height| {
            let mut s = sized(50., height);
            extra(&mut s, PropId::Contain, "size");
            element(id, s, vec![])
        };
        let tree = layout(&element(0, columns(100., Some(100.), 0.), vec![element(1, flex.clone(), vec![
            element(2, item, vec![child(3, 50.), child(4, 100.)]),
        ])]));
        let heights: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(2)) && n.border_box.height > 0.)
            .map(|n| n.border_box.height).collect();
        assert_eq!(heights, expected);
    }
}

#[test]
fn monolithic_item_extends_the_first_flex_fragment_and_gap_rule() {
    let mut col = columns(330., Some(47.), 0.);
    extra(&mut col, PropId::ColumnCount, "3");
    let mut flex = sized(110., 110.);
    flex.box_style.display = Display::Flex;
    flex.box_style.flex_wrap = makepad_web_css::FlexWrap::Wrap;
    flex.box_style.flex_direction = makepad_web_css::FlexDirection::Column;
    flex.box_style.limits_mut().column_gap = LengthPercentage::Px(10.);
    flex.box_style.limits_mut().row_gap = LengthPercentage::Px(10.);
    extra(&mut flex, PropId::ColumnRuleStyle, "solid");
    let items = (2..=5).map(|id| {
        let mut item = sized(50., 50.);
        if id == 2 { extra(&mut item, PropId::Contain, "size"); }
        element(id, item, vec![])
    }).collect();
    let tree = layout(&element(0, col, vec![element(1, flex, items)]));
    let heights: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(1)))
        .flat_map(|n| n.column_rules()).map(|r| r.rect.height).collect();
    assert_eq!(heights, [50., 47., 13.]);
}

#[test]
fn monolithic_overflow_does_not_change_the_cuts_of_parallel_items() {
    use makepad_web_css::{TrackBreadth, TrackEntry, TrackSize};
    for display in [Display::Grid, Display::TableRow] {
        let mut row = block();
        row.box_style.display = display;
        if display == Display::Grid {
            row.box_style.grid_mut().grid_template_columns = vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Fr(1.))); 2];
        }
        let mut item = block();
        if display == Display::TableRow { item.box_style.display = Display::TableCell; }
        let mut whole = sized(25., 150.);
        extra(&mut whole, PropId::Contain, "size");
        let tree = layout(&element(0, columns(100., Some(100.), 0.), vec![element(1, row, vec![
            element(2, item.clone(), vec![element(3, whole, vec![])]),
            element(4, item, vec![element(5, sized(25., 200.), vec![])]),
        ])]));
        let heights = |id| tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(id)))
            .map(|n| n.border_box.height).collect::<Vec<_>>();
        assert_eq!(heights(3), [150.], "{display:?}");
        assert_eq!(heights(5), [100., 100.], "{display:?}");
    }
}

#[test]
fn static_positions_between_table_rows_use_the_unfragmented_percentage_basis() {
    for display in [Display::Table, Display::TableRowGroup] {
        let mut col = columns(100., Some(100.), 0.);
        extra(&mut col, PropId::ColumnCount, "4");
        let mut table = block();
        table.box_style.display = display;
        table.box_style.position = Position::Relative;
        let mut row = block();
        row.box_style.display = Display::TableRow;
        let mut abs = block();
        abs.box_style.position = Position::Absolute;
        abs.box_style.width = LengthOrAuto::px(10.);
        abs.box_style.height = LengthOrAuto::Length(LengthPercentage::Percent(70.));
        let tree = layout(&element(0, col, vec![element(1, table, vec![
            element(2, row.clone(), vec![element(3, sized(25., 120.), vec![])]),
            element(4, abs, vec![]),
            element(5, row, vec![element(6, sized(25., 280.), vec![])]),
        ])]));
        let pieces = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(4)))
            .map(|n| n.border_box).collect::<Vec<_>>();
        assert_eq!(pieces, [Rect::new(25., 20., 10., 80.), Rect::new(50., 0., 10., 100.),
            Rect::new(75., 0., 10., 100.)], "{display:?}");
    }
}

#[test]
fn positioned_grid_children_follow_rows_moved_by_column_breaks() {
    use makepad_web_css::{GridLine, TrackBreadth, TrackEntry, TrackSize};
    let fixed = |px| TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(px))));
    for lanes in [false, true] {
        let mut grid = block();
        grid.box_style.display = Display::Grid;
        grid.box_style.position = Position::Relative;
        grid.box_style.width = LengthOrAuto::px(50.);
        if lanes { grid.box_style.ext.get_or_insert_with(Default::default).display_css = Some("grid-lanes"); }
        grid.box_style.grid_mut().grid_template_rows =
            vec![fixed(50.), TrackEntry::Size(TrackSize::Single(TrackBreadth::Auto)), fixed(50.)];
        let mut row = block();
        row.box_style.grid_mut().grid_row_start = GridLine::Line(2);
        row.box_style.width = LengthOrAuto::px(50.);
        let mut avoid = sized(50., 50.);
        extra(&mut avoid, PropId::BreakInside, "avoid");
        let mut on_line = sized(10., 10.);
        on_line.box_style.position = Position::Absolute;
        on_line.box_style.grid_mut().grid_row_start = GridLine::Line(3);
        on_line.box_style.pos_mut().inset.top = LengthOrAuto::px(0.);
        let mut at_end = sized(10., 10.);
        at_end.box_style.position = Position::Absolute;
        at_end.box_style.pos_mut().inset.bottom = LengthOrAuto::px(0.);
        let tree = layout(&element(0, columns(100., Some(100.), 0.), vec![element(1, grid.clone(), vec![
            element(2, row.clone(), vec![element(3, sized(50., 20.), vec![]), element(4, avoid, vec![])]),
            element(5, on_line, vec![]), element(6, at_end, vec![]),
        ])]));
        // The second row grows from 70px to 100px as its last child moves.
        assert_eq!(tree.border_box(LayoutNodeId(5)), Some(Rect::new(50., 50., 10., 10.)));
        assert_eq!(tree.border_box(LayoutNodeId(6)), Some(Rect::new(50., 90., 10., 10.)));
        // A forced break after an empty first row still advances a column.
        extra(&mut row, PropId::BreakBefore, "column");
        row.box_style.height = LengthOrAuto::px(30.);
        let tree = layout(&element(0, columns(100., Some(100.), 0.), vec![element(1, grid, vec![element(2, row, vec![])])]));
        assert_eq!(tree.border_box(LayoutNodeId(2)), Some(Rect::new(50., 0., 50., 30.)));
    }
}

#[test]
fn growth_after_a_deferred_grid_row_leaves_completed_spanners_alone() {
    use makepad_web_css::{GridLine, TrackBreadth, TrackEntry, TrackSize};
    let mut grid = block();
    grid.box_style.display = Display::Grid;
    grid.box_style.ext.get_or_insert_with(Default::default).display_css = Some("grid-lanes");
    grid.box_style.grid_mut().grid_template_rows = vec![
        TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(40.)))),
        TrackEntry::Size(TrackSize::Single(TrackBreadth::Auto)),
    ];
    let row = |line| {
        let mut s = block();
        s.box_style.width = LengthOrAuto::px(10.);
        s.box_style.grid_mut().grid_row_start = GridLine::Line(line);
        s
    };
    let mut span = row(1);
    span.box_style.grid_mut().grid_row_end = GridLine::Span(2);
    let mut deferred = row(2);
    extra(&mut deferred, PropId::BreakBefore, "column");
    let mut last = sized(10., 20.);
    extra(&mut last, PropId::BreakBefore, "column");
    let tree = layout(&element(0, columns(100., Some(100.), 0.), vec![element(1, grid, vec![
        element(2, row(1), vec![]), element(3, span, vec![]),
        element(4, deferred, vec![element(5, sized(10., 20.), vec![]), element(6, last, vec![])]),
        element(7, row(2), vec![]),
    ])]));
    let heights = |id| tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(id)))
        .map(|n| n.border_box.height).collect::<Vec<_>>();
    assert_eq!(heights(3), [80.]);
    assert_eq!(heights(7), [100., 20.]);
}

#[test]
fn a_break_inside_a_row_span_preserves_later_grid_tracks() {
    use makepad_web_css::{GridLine, TrackBreadth, TrackEntry, TrackSize};
    let mut grid = sized(60., 140.);
    grid.box_style.display = Display::Grid;
    grid.box_style.grid_mut().grid_template_rows = vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Fr(1.))); 5];
    grid.box_style.limits_mut().row_gap = LengthPercentage::Px(10.);
    extra(&mut grid, PropId::RowRuleStyle, "solid");
    extra(&mut grid, PropId::RowRuleWidth, "10px");
    let mut span = block();
    span.box_style.display = Display::Grid;
    span.box_style.grid_mut().grid_row_start = GridLine::Line(2);
    span.box_style.grid_mut().grid_row_end = GridLine::Span(3);
    extra(&mut span, PropId::GridTemplateRows, "subgrid");
    let tree = layout(&element(0, columns(120., Some(80.), 0.), vec![
        element(1, grid, vec![element(2, span, vec![])]),
    ]));
    let rules: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(1)))
        .flat_map(|n| n.column_rules()).map(|r| r.rect).collect();
    assert_eq!(rules, [Rect::new(0., 20., 60., 10.), Rect::new(60., 30., 60., 10.)]);
}

#[test]
fn gap_rules_follow_grid_spans_and_lane_boundaries() {
    use makepad_web_css::{GridLine, TrackBreadth, TrackEntry, TrackSize};
    for lanes in [false, true] {
        let mut s = block();
        s.box_style.width = LengthOrAuto::px(50.);
        s.box_style.display = Display::Grid;
        let track = TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(20.))));
        s.box_style.grid_mut().grid_template_columns = vec![track; 2];
        s.box_style.limits_mut().column_gap = LengthPercentage::Px(10.);
        s.box_style.limits_mut().row_gap = LengthPercentage::Px(10.);
        s.box_style.padding.left = LengthPercentage::Px(2.);
        extra(&mut s, PropId::ColumnRuleStyle, "solid");
        extra(&mut s, PropId::ColumnRuleWidth, "4px");
        extra(&mut s, PropId::RowRuleStyle, "solid");
        extra(&mut s, PropId::RowRuleWidth, "2px");
        if lanes { s.box_style.ext.as_mut().unwrap().display_css = Some("grid-lanes"); }
        let mut spanning = sized(50., 10.);
        spanning.box_style.grid_mut().grid_column_end = GridLine::Span(2);
        let tree = layout(&element(0, s, vec![
            element(1, sized(20., 20.), vec![]), element(2, sized(20., 20.), vec![]), element(3, spanning, vec![]),
        ]));
        let rules: Vec<_> = tree.root().unwrap().column_rules().iter().map(|r| r.rect).collect();
        assert_eq!(rules[0], Rect::new(25., 0., 4., 20.));
        if lanes {
            assert_eq!(rules[1..], [Rect::new(2., 24., 20., 2.), Rect::new(32., 24., 20., 2.)]);
        } else {
            assert_eq!(rules[1..], [Rect::new(2., 24., 50., 2.)]);
        }
    }
}

#[test]
fn grid_rules_use_caps_at_dangling_endpoints() {
    use makepad_web_css::{TrackBreadth, TrackEntry, TrackSize};
    let mut s = block();
    s.box_style.display = Display::Grid;
    let track = TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(20.))));
    s.box_style.grid_mut().grid_template_columns = vec![track.clone(); 3];
    s.box_style.grid_mut().grid_template_rows = vec![track; 3];
    s.box_style.limits_mut().column_gap = LengthPercentage::Px(10.);
    s.box_style.limits_mut().row_gap = LengthPercentage::Px(10.);
    for id in [PropId::ColumnRuleStyle, PropId::RowRuleStyle] { extra(&mut s, id, "solid"); }
    for id in [PropId::ColumnRuleVisibilityItems, PropId::RowRuleVisibilityItems] { extra(&mut s, id, "between"); }
    for id in [PropId::ColumnRuleWidth, PropId::RowRuleWidth] { extra(&mut s, id, "4px"); }
    extra(&mut s, PropId::ColumnRuleInsetJunctionEnd, "overlap-join");
    extra(&mut s, PropId::ColumnRuleInsetCapEnd, "50%");
    let items = (1..=5).map(|id| element(id, sized(20.,20.), vec![])).collect();
    let tree = layout(&element(0, s, items));
    let rules = tree.root().unwrap().column_rules();
    assert_eq!(rules[0].rect, Rect::new(23.,0.,4.,45.));
    assert_eq!(rules[1].rect, Rect::new(53.,0.,4.,27.));
}

#[test]
fn grid_intersection_breaks_follow_gutters_next_to_a_spanner() {
    use makepad_web_css::{GridLine, TrackBreadth, TrackEntry, TrackSize};
    let mut s = block();
    s.box_style.display = Display::Grid;
    let track = TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(20.))));
    s.box_style.grid_mut().grid_template_columns = vec![track.clone(); 2];
    s.box_style.grid_mut().grid_template_rows = vec![track; 2];
    s.box_style.limits_mut().column_gap = LengthPercentage::Px(10.);
    s.box_style.limits_mut().row_gap = LengthPercentage::Px(10.);
    for id in [PropId::ColumnRuleStyle, PropId::RowRuleStyle] { extra(&mut s, id, "solid"); }
    for id in [PropId::ColumnRuleVisibilityItems, PropId::RowRuleVisibilityItems] { extra(&mut s, id, "around"); }
    for id in [PropId::ColumnRuleBreak, PropId::RowRuleBreak] { extra(&mut s, id, "intersection"); }
    let mut item = sized(20.,50.);
    item.box_style.grid_mut().grid_row_start = GridLine::Line(1);
    item.box_style.grid_mut().grid_row_end = GridLine::Line(3);
    let tree = layout(&element(0, s, vec![element(1, item, vec![])]));
    let rules = tree.root().unwrap().column_rules();
    assert_eq!(rules.len(), 2);
    assert_eq!((rules[0].rect.y, rules[0].rect.height), (0., 20.));
    assert_eq!((rules[1].rect.y, rules[1].rect.height), (30., 20.));
}

#[test]
fn overlapping_lane_gutters_form_one_junction() {
    use makepad_web_css::{GridLine, TrackBreadth, TrackEntry, TrackSize};
    let mut s = block();
    s.box_style.display = Display::Grid;
    let track = TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(20.))));
    s.box_style.grid_mut().grid_template_columns = vec![track; 2];
    s.box_style.limits_mut().column_gap = LengthPercentage::Px(10.);
    s.box_style.limits_mut().row_gap = LengthPercentage::Px(10.);
    extra(&mut s, PropId::ColumnRuleStyle, "solid");
    extra(&mut s, PropId::ColumnRuleWidth, "4px");
    extra(&mut s, PropId::ColumnRuleBreak, "intersection");
    extra(&mut s, PropId::ColumnRuleInsetJunctionStart, "50%");
    extra(&mut s, PropId::ColumnRuleInsetJunctionEnd, "50%");
    s.box_style.ext.as_mut().unwrap().display_css = Some("grid-lanes");
    let items = [30.,30.,34.,26.].into_iter().enumerate().map(|(i,h)| {
        let mut item = sized(20., h);
        item.box_style.grid_mut().grid_column_start = GridLine::Line(1 + i as i32 / 2);
        element(i as u32 + 1, item, vec![])
    }).collect();
    let tree = layout(&element(0, s, items));
    let rules = tree.root().unwrap().column_rules();
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].rect, Rect::new(23.,0.,4.,23.));
    assert_eq!(rules[1].rect, Rect::new(23.,51.,4.,19.));
}

#[test]
fn fragmented_empty_rows_keep_their_rule_pattern() {
    use makepad_web_css::{TrackBreadth, TrackEntry, TrackSize};
    let mut s = block();
    s.box_style.display = Display::Grid;
    let track = TrackEntry::Size(TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(20.))));
    s.box_style.grid_mut().grid_template_columns = vec![track.clone(); 2];
    s.box_style.grid_mut().grid_template_rows = vec![track; 4];
    s.box_style.limits_mut().row_gap = LengthPercentage::Px(10.);
    extra(&mut s, PropId::RowRuleStyle, "solid");
    extra(&mut s, PropId::RowRuleWidth, "2px, 4px, 6px");
    let tree = layout(&element(0, columns(90., Some(55.), 10.), vec![element(1,s,vec![])]));
    let rules: Vec<_> = tree.nodes.iter().flat_map(|node| node.column_rules()).map(|r| r.rect).collect();
    assert_eq!(rules, [Rect::new(0.,24.,40.,2.), Rect::new(50.,22.,40.,6.)]);
}

#[test]
fn flex_rule_lists_follow_placement_and_use_distributed_space() {
    let mut s = sized(120., 20.);
    s.box_style.display = Display::Flex;
    s.box_style.flex_direction = makepad_web_css::FlexDirection::RowReverse;
    s.box_style.justify_content = makepad_web_css::JustifyContent::SpaceBetween;
    extra(&mut s, PropId::ColumnRuleStyle, "solid");
    extra(&mut s, PropId::ColumnRuleWidth, "4px, 2px");
    extra(&mut s, PropId::ColumnRuleInsetCapStart, "3px");
    let tree = layout(&element(0, s, (1..=3).map(|id| element(id, sized(20., 10.), vec![])).collect()));
    let rules: Vec<_> = tree.root().unwrap().column_rules().iter().map(|r| r.rect).collect();
    assert_eq!(rules, [Rect::new(83., 3., 4., 17.), Rect::new(34., 3., 2., 17.)]);
}

#[test]
fn fragmented_flex_drops_rules_with_distributed_row_gaps() {
    let mut flex = sized(100., 180.);
    flex.box_style.display = Display::Flex;
    flex.box_style.flex_wrap = makepad_web_css::FlexWrap::Wrap;
    flex.box_style.align_content = makepad_web_css::AlignContent::SpaceBetween;
    extra(&mut flex, PropId::RowRuleStyle, "solid");
    extra(&mut flex, PropId::RowRuleWidth, "5px");
    let items = (2..8).map(|id| element(id, sized(50., 50.), vec![])).collect();
    let rows = element(1, flex, items);
    assert_eq!(layout(&rows).root().unwrap().column_rules().len(), 2);
    let tree = layout(&element(0, columns(210., Some(60.), 10.), vec![rows]));
    assert!(tree.nodes.iter().all(|node| node.column_rules().is_empty()));
}

#[test]
fn wrapped_column_rules_repeat_cut_and_overlap_in_logical_order() {
    let mut s = columns(140., Some(90.), 10.);
    extra(&mut s, PropId::ColumnCount, "3");
    extra(&mut s, PropId::ColumnHeight, "40px");
    s.box_style.limits_mut().row_gap = LengthPercentage::Px(10.);
    extra(&mut s, PropId::ColumnRuleStyle, "solid");
    extra(&mut s, PropId::ColumnRuleWidth, "2px, 4px");
    extra(&mut s, PropId::RowRuleStyle, "solid");
    extra(&mut s, PropId::RowRuleWidth, "6px");
    let rects = |style| {
        let tree = layout(&element(0, style, vec![element(1, sized(40., 240.), vec![])]));
        tree.root().unwrap().column_rules().iter().map(|r| r.rect).collect::<Vec<_>>()
    };
    assert_eq!(rects(s.clone()), [Rect::new(44.,0.,2.,40.), Rect::new(93.,0.,4.,40.),
        Rect::new(44.,50.,2.,40.), Rect::new(93.,50.,4.,40.), Rect::new(0.,42.,140.,6.)]);
    extra(&mut s, PropId::ColumnRuleBreak, "none");
    assert_eq!(rects(s.clone()), [Rect::new(44.,0.,2.,90.), Rect::new(93.,0.,4.,90.), Rect::new(0.,42.,140.,6.)]);
    extra(&mut s, PropId::ColumnRuleBreak, "intersection");
    extra(&mut s, PropId::RowRuleBreak, "intersection");
    extra(&mut s, PropId::RuleOverlap, "column-over-row");
    assert_eq!(rects(s), [Rect::new(0.,42.,40.,6.), Rect::new(50.,42.,40.,6.), Rect::new(100.,42.,40.,6.),
        Rect::new(44.,0.,2.,40.), Rect::new(93.,0.,4.,40.), Rect::new(44.,50.,2.,40.), Rect::new(93.,50.,4.,40.)]);
}

#[test]
fn overflow_columns_keep_the_row_pitch_beyond_the_used_count() {
    for (count, gap, width, n, x) in [(1, 0., 100., 500, 50000.), (479, 0., 100., 958, 200.), (100, 1.01, 0., 100, 101.)] {
        let mut col = columns(width, Some(1.), gap);
        extra(&mut col, PropId::ColumnCount, &count.to_string());
        let tree = layout(&element(0, col, vec![element(1, sized(1., n as f32), vec![]),
            element(2, sized(1., 1.), vec![])]));
        assert_eq!(tree.border_box(LayoutNodeId(2)).unwrap().x, x);
    }
}

#[test]
fn forced_column_break_preserves_the_following_margin_even_after_an_empty_box() {
    for (height, before) in [(0., false), (90., true)] {
        let mut a = sized(40., height);
        let mut b = sized(40., 70.);
        b.box_style.margin.top = LengthOrAuto::px(30.);
        if before { extra(&mut b, PropId::BreakBefore, "column"); }
        else { extra(&mut a, PropId::BreakAfter, "column"); }
        let tree = layout(&element(0, columns(100., Some(100.), 20.),
            vec![element(1, a, vec![]), element(2, b, vec![])]));
        assert_eq!(tree.border_box(LayoutNodeId(2)), Some(Rect::new(60., 30., 40., 70.)));
    }
}

#[test]
fn table_body_slices_exclude_repeated_sections() {
    let section = |id, display, height| {
        let mut group = block();
        group.box_style.display = display;
        if display != Display::TableRowGroup { extra(&mut group, PropId::BreakInside, "avoid"); }
        let mut row = block();
        row.box_style.display = Display::TableRow;
        let mut cell = block();
        cell.box_style.display = Display::TableCell;
        let mut positioned = Vec::new();
        if display == Display::TableHeaderGroup {
            group.box_style.position = Position::Relative;
            for (id, position) in [(14, Position::Absolute), (15, Position::Fixed)] {
                let mut child = sized(5., 5.);
                child.box_style.position = position;
                positioned.push(element(id, child, vec![]));
            }
        }
        element(id, group, vec![element(id+1, row, vec![element(id+2, cell,
            vec![element(id+3, sized(30., height), positioned)])])])
    };
    for (header, footer) in [(0., 20.), (10., 0.), (10., 20.)] {
        let mut table = block();
        table.box_style.display = Display::Table;
        let mut groups = Vec::new();
        if header > 0. { groups.push(section(2, Display::TableHeaderGroup, header)); }
        let room = 100. - header - footer;
        groups.push(section(6, Display::TableRowGroup, room * 3.));
        if footer > 0. { groups.push(section(10, Display::TableFooterGroup, footer)); }
        let tree = layout(&element(0, columns(70., Some(100.), 10.), vec![element(1, table, groups)]));
        let body: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(9))).map(|n| n.border_box).collect();
        assert_eq!(body, [0., 40., 80.].map(|x| Rect::new(x, header, 30., room)));
        if header > 0. {
            let captured: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(14))).map(|n| n.border_box).collect();
            assert_eq!(captured, [0., 40., 80.].map(|x| Rect::new(x, 0., 5., 5.)));
            assert_eq!(tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(15))).count(), 1);
        }
    }
}

#[test]
fn stretched_flex_item_uses_its_spare_height_before_growing_the_row() {
    let mut flex = block();
    flex.box_style.display = Display::Flex;
    let parts = [80., 30.].into_iter().enumerate().map(|(i, h)| {
        let mut part = sized(25., h);
        extra(&mut part, PropId::BreakInside, "avoid");
        element(i as u32 + 3, part, vec![])
    }).collect();
    let tree = layout(&element(0, columns(100., Some(100.), 0.), vec![element(1, flex, vec![
        element(2, block(), parts), element(5, sized(25., 200.), vec![])])]));
    let item: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(2))).map(|n| n.border_box.height).collect();
    assert_eq!(item, [100., 100.]);
    assert_eq!(tree.border_box(LayoutNodeId(4)), Some(Rect::new(50., 0., 25., 30.)));
}

#[test]
fn auto_flex_height_stops_at_maximum_despite_forced_breaks() {
    let mut flex = block();
    flex.box_style.display = Display::Flex;
    flex.box_style.flex_wrap = makepad_web_css::FlexWrap::Wrap;
    flex.box_style.limits_mut().max_height = LengthOrAuto::px(150.);
    let mut item = sized(50., 20.);
    extra(&mut item, PropId::BreakAfter, "column");
    let items = (2..5).map(|id| element(id, item.clone(), vec![])).collect();
    let tree = layout(&element(0, columns(100., Some(100.), 0.), vec![element(1, flex, items)]));
    let heights: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(1))).map(|n| n.border_box.height).collect();
    assert_eq!(heights, [100., 50., 0.]);
    assert_eq!(tree.border_box(LayoutNodeId(4)), Some(Rect::new(100., 0., 50., 20.)));
}

#[test]
fn cloned_borders_leave_content_room_in_zero_height_columns() {
    let mut child = sized(40., 2.);
    extra(&mut child, PropId::BoxDecorationBreak, "clone");
    child.box_style.border_width.top = 5.;
    child.box_style.border_width.bottom = 5.;
    child.box_style.paint_mut().border_style = [makepad_web_types::BorderStyle::Solid; 4];
    let tree = layout(&element(0, columns(100., Some(0.), 0.), vec![element(1, child, vec![])]));
    let rects: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(1))).map(|n| n.border_box).collect();
    assert_eq!(rects, [0., 50.].map(|x| Rect::new(x, 0., 40., 11.)));
}
