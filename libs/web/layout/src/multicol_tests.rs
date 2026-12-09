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
        *marker = Some(MarkerInput { text: "*".into(), style: None, from_content: false });
    }
    let tree = layout(&LayoutInputNode::element(0, "ol", block(), vec![li]));
    let item = tree.find(LayoutNodeId(1)).unwrap();
    let (image, rect) = item.marker_image.unwrap();
    assert_eq!(image, picture);
    assert_eq!((rect.width, rect.height), (9., 7.));
    assert!((rect.right() + gap - item.border_box.x).abs() < 0.001);
    assert_eq!(rect.bottom(), item.lines[0].baseline);
    assert!(item.marker.is_none());
}

#[test]
fn body_overflow_propagation_stops_at_contain_paint() {
    let mut body = block();
    body.box_style.overflow_y = Overflow::Hidden;
    body.box_style.background_color = Color::BLACK;
    for (on_root, containment, propagates) in [(false, "", true), (true, "paint", false),
        (false, "paint", false), (true, "layout", false), (false, "layout", false)] {
        let (mut html, mut child) = (block(), body.clone());
        extra(if on_root { &mut html } else { &mut child }, PropId::Contain, containment);
        let root = LayoutInputNode::element(0, "html", html, vec![LayoutInputNode::element(1, "body", child, vec![])]);
        assert_eq!(crate::propagated_body(&root), propagates.then_some(LayoutNodeId(1)));
        assert_eq!(layout(&root).canvas_background_node, propagates.then_some(1));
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
        if let Some(max) = max { parent.box_style.max_height = LengthOrAuto::px(max) }
        let wrapper = LayoutInputNode::element(1, "div", parent,
            vec![LayoutInputNode::element(2, "div", child.clone(), vec![])]);
        let tree = layout(&LayoutInputNode::element(0, "div", root.clone(), vec![wrapper]));
        let leaf = tree.find(LayoutNodeId(2)).unwrap();
        assert_eq!(leaf.trimmed_margins.top, -6.);
        assert_eq!(leaf.trimmed_margins.bottom, if max.is_none() { 12. } else { 0. });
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
    s.box_style.column_gap = LengthPercentage::Px(gap);
    s.box_style.column_gap_normal = false;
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
    assert_eq!(root.column_boxes, [7.,127.,247.].map(|x| Rect::new(x,0.,100.,40.)));
    assert_eq!(root.column_rules.iter().map(|r| r.rect).collect::<Vec<_>>(),
        [Rect::new(115.,0.,4.,40.),Rect::new(235.,0.,4.,40.)]);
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
    assert_eq!(a.trimmed_margins.top,5.);
    assert_eq!(a.trimmed_margins.bottom,0.);
    assert_eq!(z.trimmed_margins.bottom,7.);
    assert_eq!(z.border_box,Rect::new(0.,42.,100.,10.));
    assert_eq!(tree.root().unwrap().column_boxes, [Rect::new(0.,17.,50.,20.),Rect::new(50.,17.,50.,20.)]);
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
        assert_eq!(tree.root().unwrap().column_boxes,[Rect::new(x,0.,40.,50.),Rect::new(x,50.,40.,50.)],"{mode}");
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
    c.box_style.border_style = [makepad_web_types::BorderStyle::Solid;4];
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
    assert_eq!(tree.find(LayoutNodeId(1)).unwrap().trimmed_margins.top, 20.);
    assert_eq!(tree.find(LayoutNodeId(3)).unwrap().trimmed_margins.bottom, 20.);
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
            clamp: Default::default(), fonts: Default::default() };
        let row = crate::multicol::layout_rows(&mut ctx, &b, 200., None);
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
    assert_eq!(tree.root().unwrap().column_boxes.len(), 3);
    assert!(tree.find(LayoutNodeId(3)).is_some());
    assert!(tree.find(LayoutNodeId(4)).is_none() && tree.find(LayoutNodeId(5)).is_none());
}

#[test]
fn definite_height_multicol_max_content_uses_column_width() {
    let mut col = columns(900., Some(80.), 0.);
    col.box_style.width = LengthOrAuto::Auto;
    col.box_style.max_width = LengthOrAuto::MaxContent;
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
    assert_eq!(normal.root().unwrap().column_boxes, [0.,120.].map(|x| Rect::new(x,0.,100.,20.)));
    let mut zero = col.clone();
    zero.box_style.column_gap = LengthPercentage::Px(0.);
    zero.box_style.column_gap_normal = false;
    let zero = layout(&element(0, zero, kids()));
    assert_eq!(zero.root().unwrap().column_boxes, [0.,110.].map(|x| Rect::new(x,0.,110.,20.)));
    use makepad_web_css::{TrackBreadth, TrackEntry, TrackSize};
    col.box_style.display = Display::Grid;
    col.box_style.grid_template_columns = vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Fr(1.))); 2];
    let grid = layout(&element(0, col, kids()));
    assert_eq!(grid.border_box(LayoutNodeId(2)).unwrap().x, 110., "normal grid gap is zero");
}

#[test]
fn fieldset_multicol_content_uses_definite_height() {
    let mut style = columns(300., Some(100.), 0.);
    extra(&mut style, PropId::ColumnCount, "3");
    let fieldset = LayoutInputNode::element(1, "fieldset", style, vec![element(2, sized(40., 450.), vec![])]);
    let tree = layout(&fieldset);
    let columns = &tree.nodes.iter().find(|n| n.id.is_none() && !n.column_boxes.is_empty()).unwrap().column_boxes;
    assert_eq!(columns.len(), 5);
    assert!(columns.iter().all(|rect| rect.height == 100.));
}
