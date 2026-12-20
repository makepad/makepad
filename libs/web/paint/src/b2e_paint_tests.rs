#![forbid(unsafe_code)]

use super::*;
use makepad_web_css::{BackgroundImage, BoxStyle, BgPicture, PropId};
use makepad_web_layout::{compute_layout, LayoutInputNode};
use makepad_web_types::{BlendMode, Color, FixedTextMeasurer, ImageHandle, PictureRef};
use std::sync::Arc;

fn block() -> ComputedStyle {
    ComputedStyle { box_style: BoxStyle { display: Display::Block, ..Default::default() }, ..Default::default() }
}

#[test]
fn will_change_respects_the_parent_layout_and_root_filter_exception() {
    use makepad_web_layout::LayoutNodeId;
    for (hint, context) in [("opacity", true), ("transform", false)] {
        let mut inline = ComputedStyle::default();
        inline.box_style.display = Display::Inline;
        inline.box_style.fx_mut().will_change.push(hint.into());
        let root = LayoutInputNode::element(1, "div", block(), vec![
            LayoutInputNode::element(2, "span", inline, vec![LayoutInputNode::text(3, "hi")]),
        ]);
        let tree = compute_layout(&root, Size::new(100., 50.), &mut FixedTextMeasurer);
        let span = tree.index_of(LayoutNodeId(2)).unwrap();
        assert_eq!(crate::stacking_order::is_context(&tree, span), context);
        assert_eq!(crate::stacking_order::is_hoisted_inline(&tree, span), context);
    }
    for (display, context) in [(Display::Block, false), (Display::Flex, true), (Display::Grid, true)] {
        let mut root = block();
        root.box_style.display = display;
        root.box_style.fx_mut().will_change.push("filter".into());
        let mut item = block();
        item.box_style.fx_mut().will_change.push("Z-INDEX".into());
        let mut fixed = block();
        fixed.box_style.position = Position::Fixed;
        let root = LayoutInputNode::element(1, "div", root, vec![
            LayoutInputNode::element(2, "div", item, vec![]),
            LayoutInputNode::element(3, "div", fixed, vec![]),
        ]);
        let tree = compute_layout(&root, Size::new(100., 50.), &mut FixedTextMeasurer);
        assert_eq!(crate::stacking_order::is_context(&tree, tree.index_of(LayoutNodeId(2)).unwrap()), context);
        assert!(crate::stacking_order::is_viewport_fixed(&tree, tree.index_of(LayoutNodeId(3)).unwrap()));
    }
}

#[test]
fn outside_markers_hit_the_list_item_across_their_line() {
    use crate::{hit_test, hit_test_indexed, PaintIndex};
    use makepad_web_css::{LineHeight, TextTransform};
    use makepad_web_layout::{LayoutNodeId, MarkerInput};
    use makepad_web_types::Point;

    let mut list = block();
    list.box_style.padding.left = makepad_web_css::LengthPercentage::Px(80.);
    let mut item = block();
    item.box_style.display = Display::ListItem;
    Arc::make_mut(&mut item.inherited).line_height = LineHeight::Px(50.);
    let mut own = item.anonymous_block();
    Arc::make_mut(&mut own.inherited).text_transform = TextTransform::Uppercase;
    let mut text = LayoutInputNode::element(2, "li", item.clone(), vec![]);
    if let LayoutInputNode::Element { marker, .. } = &mut text {
        *marker = Some(Box::new(MarkerInput { text: "ii.".into(), style: Some(Arc::new(own)), from_content: true }));
    }
    item.box_style.ext.get_or_insert_with(Default::default).marker_picture = Some(BgPicture {
        picture: PictureRef::Image(ImageHandle(1)), natural: Size::new(30., 20.),
    });
    let image = LayoutInputNode::element(3, "li", item, vec![]);
    let root = LayoutInputNode::element(1, "ul", list, vec![text, image]);
    let tree = compute_layout(&root, Size::new(200., 150.), &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);
    let li = tree.find(LayoutNodeId(2)).unwrap();
    assert_eq!(li.marker().unwrap().text, "II.");
    assert_eq!(li.border_box.height, 50.);
    for (id, y) in [(2, 3.), (2, 25.), (3, 53.), (3, 75.)] {
        let p = Point::new(65., y);
        assert_eq!(hit_test(&tree, p).unwrap().node, LayoutNodeId(id));
        assert_eq!(hit_test_indexed(&tree, &index, p).unwrap().node, LayoutNodeId(id));
    }
}

#[test]
fn paint_marker_image_and_column_rules_and_background_blend_mode() {
    let mut style = block();
    let bs = &mut style.box_style;
    let image = ImageHandle(7);
    bs.paint_mut().background_color = Color::WHITE;
    bs.paint_mut().background_images.push(BackgroundImage::Url("paper.png".into()));
    bs.paint_mut().background_pictures.push(Some(BgPicture { picture: PictureRef::Image(image), natural: Size::new(4., 4.) }));
    bs.ext.get_or_insert_with(Default::default).set_extra(PropId::BackgroundBlendMode, Some("multiply".into()));
    let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, "text")]);
    let mut tree = compute_layout(&root, Size::new(100., 50.), &mut FixedTextMeasurer);
    let rect = Rect::new(5., 5., 3., 9.);
    tree.nodes[0].set_marker_image(Some((PictureRef::Image(image), rect)));
    tree.nodes[0].edit_rare(|r| r.column_rules.push(CollapsedSeg { rect, horizontal: false, style: BorderStyle::Solid, color: Color::BLACK }));
    let items = build_display_list(&tree, tree.viewport).items;
    let phases: Vec<_> = items.iter().filter_map(|item| Some(match item {
        DisplayItem::PushGroup { blend: BlendMode::Normal, isolate: true } => "background",
        DisplayItem::FillRect { color: Color::WHITE, .. } => "color",
        DisplayItem::PushGroup { blend: BlendMode::Multiply, .. } => "multiply",
        DisplayItem::FillImage(_) => "layer",
        DisplayItem::FillRect { color: Color::BLACK, .. } => "rule",
        DisplayItem::DrawImage { rect: r, image: im } if *r == rect && *im == image => "marker",
        DisplayItem::TextRun { .. } => "text",
        _ => return None,
    })).collect();
    assert_eq!(phases, ["background", "color", "multiply", "layer", "rule", "marker", "text"]);
}

#[test]
fn paint_first_line_background_and_webkit_text_fill_color() {
    let red = Color::rgb(255, 0, 0);
    let mut style = block();
    Arc::make_mut(&mut style.inherited).white_space = makepad_web_css::WhiteSpace::Pre;
    style.box_style.misc_mut().std_line_clamp = Some(makepad_web_css::LineClamp { lines: Some(1), ellipsis: Some("…".into()) });
    let mut first = style.clone();
    first.box_style.paint_mut().background_color = red;
    let font = Arc::make_mut(&mut first.inherited);
    font.color = Color::WHITE;
    let ext = font.ext.get_or_insert_with(Default::default);
    Arc::make_mut(ext).set_extra(PropId::WebkitTextFillColor, Some("rgb(0, 128, 0)".into()));
    style.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(first));
    let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, "ink\nnext")]);
    let tree = compute_layout(&root, Size::new(200., 100.), &mut FixedTextMeasurer);
    let list = build_display_list(&tree, tree.viewport);
    let items = &list.items;
    let backgrounds: Vec<_> = items.iter().filter_map(|i| match i {
        DisplayItem::FillRect { rect, color, .. } if *color == red => Some(rect), _ => None,
    }).collect();
    assert_eq!(backgrounds.len(), 1);
    assert!(backgrounds[0].width > 0. && backgrounds[0].width < 200.);
    assert!(list.text_runs().any(|run| run.color == Color::rgb(0, 128, 0) && run.text == "ink"));
    assert!(list.text_runs().any(|run| run.color == Color::BLACK && run.text == "…"),
        "the generated block ellipsis keeps its container ink");
}

#[test]
fn first_line_top_and_bottom_backgrounds_use_the_parent_font_height() {
    use makepad_web_css::LineHeight;
    for (align, parent_px, child_px) in [(VerticalAlign::Top, 60., 75.), (VerticalAlign::Bottom, 20., 100.)] {
        let mut parent = block();
        let font = Arc::make_mut(&mut parent.inherited);
        font.font_family = makepad_web_types::FontSpec::families_from_strs(&["Ahem"]);
        font.font_size = parent_px;
        font.line_height = LineHeight::Number(1.);
        let mut first = parent.clone();
        first.box_style.paint_mut().background_color = Color::rgb(215, 72, 40);
        first.box_style.misc_mut().vertical_align = align;
        parent.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(first));
        let mut inner = ComputedStyle { inherited: parent.inherited.clone(), ..Default::default() };
        inner.box_style.display = Display::Inline;
        inner.box_style.misc_mut().vertical_align = align;
        Arc::make_mut(&mut inner.inherited).font_size = child_px;
        let root = LayoutInputNode::element(1, "div", parent, vec![
            LayoutInputNode::text(2, "X"),
            LayoutInputNode::element(3, "span", inner, vec![LayoutInputNode::text(4, "X")]),
            LayoutInputNode::text(5, "X"),
        ]);
        let tree = compute_layout(&root, Size::new(240., 140.), &mut crate::AhemTextMeasurer);
        let line = &tree.nodes[0].lines[0];
        assert!(line.rect.height >= child_px);
        let y = if align == VerticalAlign::Top { line.rect.y } else { line.rect.bottom() - parent_px };
        let expected = Rect::new(line.rect.x, y, parent_px * 2. + child_px, parent_px);
        check_first_line_paint(&tree, Color::rgb(215, 72, 40), expected);
    }
}

#[test]
fn first_line_background_only_reaches_the_leading_anonymous_block() {
    let color = Color::rgb(255, 165, 0);
    let mut parent = block();
    let mut first = parent.clone();
    first.box_style.paint_mut().background_color = color;
    parent.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(first));
    let span = LayoutInputNode::element(2, "span", ComputedStyle::default(), vec![
        LayoutInputNode::text(3, "first"),
        LayoutInputNode::element(4, "div", block(), vec![LayoutInputNode::text(5, "middle")]),
        LayoutInputNode::text(6, "last"),
    ]);
    let root = LayoutInputNode::element(1, "div", parent, vec![span]);
    let tree = compute_layout(&root, Size::new(200., 100.), &mut FixedTextMeasurer);
    let [before, middle, after] = tree.nodes[0].children[..] else { panic!("expected a block between two inline runs") };
    assert!(tree.nodes[before].id.is_none() && tree.nodes[after].id.is_none());
    assert_eq!(tree.nodes[middle].id, Some(makepad_web_layout::LayoutNodeId(4)));
    let expected = tree.nodes[before].lines[0].items.iter().find_map(|it| match it {
        LineItem::Text(t) if t.text == "first" => Some(t.rect), _ => None,
    }).unwrap();
    check_first_line_paint(&tree, color, expected);
}

#[test]
fn first_line_background_uses_first_line_font_size_and_family() {
    use makepad_web_types::{FontMetrics, FontSpec, TextMeasurer};

    struct FaceMetrics;
    impl TextMeasurer for FaceMetrics {
        fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
            let mut metrics = FixedTextMeasurer.font_metrics(font);
            if font.family_names().eq(["Custom"]) {
                metrics.ascent = font.size_px * 0.6;
                metrics.descent = font.size_px * 0.4;
            }
            metrics
        }
        fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
            FixedTextMeasurer.measure_width(font, text)
        }
    }

    let color = Color::rgb(215, 72, 40);
    let mut parent = block();
    Arc::make_mut(&mut parent.inherited).font_size = 10.;
    let mut first = parent.clone();
    let font = Arc::make_mut(&mut first.inherited);
    font.font_size = 20.;
    font.font_family = FontSpec::families_from_strs(&["Custom"]);
    font.line_height = makepad_web_css::LineHeight::Number(1.5);
    first.box_style.paint_mut().background_color = color;
    parent.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(first));
    let root = LayoutInputNode::element(1, "div", parent, vec![LayoutInputNode::text(2, "X")]);
    let tree = compute_layout(&root, Size::new(100., 60.), &mut FaceMetrics);
    let line = &tree.nodes[0].lines[0];
    assert_eq!(line.rect.height, 30.);
    assert_eq!(line.baseline, 17.);
    check_first_line_paint(&tree, color, Rect::new(0., 5., 12., 20.));
}

#[test]
fn first_line_vertical_align_length_does_not_double_shift_background() {
    let color = Color::rgb(215, 72, 40);
    let mut parent = block();
    let mut first = parent.clone();
    first.box_style.misc_mut().vertical_align = VerticalAlign::Length(10.);
    first.box_style.paint_mut().background_color = color;
    parent.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(first));
    let root = LayoutInputNode::element(1, "div", parent, vec![LayoutInputNode::text(2, "X")]);
    let tree = compute_layout(&root, Size::new(100., 60.), &mut FixedTextMeasurer);
    let [LineItem::Text(text)] = tree.nodes[0].lines[0].items.as_slice() else { panic!("expected one text run") };
    check_first_line_paint(&tree, color, text.rect);
}

fn check_first_line_paint(tree: &PaintableTree, color: Color, expected: Rect) {
    use crate::{build_display_list_windowed, rasterize_display_list, PaintIndex, SoftwareResources};
    let full = build_display_list(tree, tree.viewport);
    let win = build_display_list_windowed(tree, &PaintIndex::build(tree), tree.viewport, Size::ZERO);
    assert!(!win.has_nonroot_sticky_in_window, "exercise the windowed walk");
    for list in [&full, &win.list] {
        let backgrounds: Vec<_> = list.items.iter().filter_map(|item| match item {
            DisplayItem::FillRect { rect, color: fill, .. } if *fill == color => Some(*rect), _ => None,
        }).collect();
        assert_eq!(backgrounds, [expected]);
    }
    let resources = SoftwareResources::default();
    let full = rasterize_display_list(&full, &resources);
    let windowed = rasterize_display_list(&win.list, &resources);
    assert!(full.rgba == windowed.rgba, "first-line pixels differ between paint paths");
}

#[test]
fn windowed_paint_matches_full_walk_for_b2e_hooks() {
    use crate::{build_display_list_windowed, rasterize_display_list, PaintIndex, RgbaFramebuffer, SoftwareResources};
    use makepad_web_css::{Gradient, GradientShape, GradientStopSpec, LengthOrAuto};
    use makepad_web_layout::LayoutNodeId;

    let viewport = Size::new(100., 100.);
    let box_style = |width, height, color| {
        let mut style = block();
        style.box_style.width = LengthOrAuto::px(width);
        style.box_style.height = LengthOrAuto::px(height);
        style.box_style.paint_mut().background_color = color;
        style
    };
    let background = ImageHandle(1);
    let marker = ImageHandle(2);
    let mut root = block();
    root.box_style.paint_mut().background_color = Color::rgb(128, 255, 255);
    root.box_style.paint_mut().background_images.push(BackgroundImage::Url("paper.png".into()));
    root.box_style.paint_mut().background_pictures.push(Some(BgPicture {
        picture: PictureRef::Image(background), natural: Size::new(1., 1.),
    }));
    root.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::BackgroundBlendMode, Some("multiply".into()));

    let mut fragment = box_style(20., 8., Color::rgb(230, 160, 80));
    fragment.box_style.border_width = EdgeSizes::all(2.);
    fragment.box_style.paint_mut().border_style = [BorderStyle::Solid; 4];

    let green = Color::rgb(0, 128, 0);
    let pink = Color::rgb(255, 180, 190);
    let mut paragraph = block();
    let mut first = paragraph.clone();
    first.box_style.paint_mut().background_color = pink;
    Arc::make_mut(&mut first.inherited).color = green;
    paragraph.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(first));
    let mut span = ComputedStyle::default();
    span.box_style.display = Display::Inline;
    span.box_style.paint_mut().background_images.push(BackgroundImage::Gradient(Gradient {
        shape: GradientShape::Linear { angle_deg: 90. }, repeating: false,
        stops: vec![GradientStopSpec { color: paragraph.inherited.color, pos: None, hint: None }; 2],
    }));
    span.box_style.ext.get_or_insert_with(Default::default).set_extra(
        PropId::BackgroundImage, Some("linear-gradient(currentcolor, currentcolor)".into()),
    );
    let red = Color::rgb(255, 0, 0);
    let root = LayoutInputNode::element(1, "div", root, vec![
        LayoutInputNode::element(2, "li", box_style(0., 0., Color::TRANSPARENT), vec![]),
        LayoutInputNode::element(3, "div", box_style(5., 5., Color::TRANSPARENT), vec![]),
        LayoutInputNode::element(4, "div", fragment.clone(), vec![]),
        LayoutInputNode::element(5, "div", fragment, vec![]),
        LayoutInputNode::element(6, "p", paragraph, vec![
            LayoutInputNode::element(7, "span", span, vec![LayoutInputNode::text(8, "ink")]),
        ]),
        LayoutInputNode::element(9, "div", box_style(40., 40., Color::WHITE), vec![
            LayoutInputNode::element(10, "div", box_style(20., 20., red), vec![]),
        ]),
    ]);
    let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    let index_of = |id| tree.index_of(LayoutNodeId(id)).unwrap();
    let (li, columns, top, bottom, hidden) = (index_of(2), index_of(3), index_of(4), index_of(5), index_of(9));
    assert_eq!(tree.canvas_background_node, Some(0));
    let marker_rect = Rect::new(86., 3., 6., 6.);
    let rule_rect = Rect::new(94., 2., 2., 10.);
    let rule_color = Color::rgb(10, 60, 205);
    // Both owners are outside the viewport. Only their paint reaches into the window.
    for i in [li, columns] {
        tree.nodes[i].border_box.x = viewport.width + 10.;
        tree.nodes[i].content_box.x = viewport.width + 10.;
    }
    tree.nodes[li].set_marker_image(Some((PictureRef::Image(marker), marker_rect)));
    tree.nodes[columns].edit_rare(|r| r.column_rules.push(CollapsedSeg {
        rect: rule_rect, horizontal: false, style: BorderStyle::Solid, color: rule_color,
    }));
    tree.nodes[bottom].id = tree.nodes[top].id;
    tree.nodes[top].fragment_count = 2;
    tree.nodes[bottom].fragment_count = 2;
    tree.nodes[bottom].fragment_index = 1;
    // Retain a laid-out descendant so the painter itself must skip it.
    assert_eq!(tree.nodes[hidden].children.len(), 1);
    Arc::make_mut(&mut tree.nodes[hidden].style).box_style.ext.get_or_insert_with(Default::default)
        .set_extra(PropId::ContentVisibility, Some("hidden".into()));

    let full = build_display_list(&tree, viewport);
    let win = build_display_list_windowed(&tree, &PaintIndex::build(&tree), viewport, Size::ZERO);
    assert!(!win.has_nonroot_sticky_in_window, "exercise the windowed walk without falling back");
    for list in [&full, &win.list] {
        assert_eq!(list.background, Color::TRANSPARENT);
        let items = &list.items;
        assert!(items.iter().any(|i| matches!(i, DisplayItem::PushGroup { blend: BlendMode::Multiply, .. })));
        assert!(items.iter().any(|i| matches!(i, DisplayItem::DrawImage { rect, image } if *rect == marker_rect && *image == marker)));
        assert!(items.iter().any(|i| matches!(i, DisplayItem::FillRect { rect, color, .. } if *rect == rule_rect && *color == rule_color)));
        assert!(items.iter().any(|i| matches!(i, DisplayItem::PushClip { rect, .. } if rect.bottom() == tree.nodes[top].border_box.bottom())));
        assert!(items.iter().any(|i| matches!(i, DisplayItem::PushClip { rect, .. } if rect.y == tree.nodes[bottom].border_box.y)));
        assert!(items.iter().any(|i| matches!(i, DisplayItem::FillRect { color, .. } if *color == pink)));
        assert!(items.iter().any(|i| matches!(i, DisplayItem::FillGradient(g)
            if g.fill.stops.len() >= 2 && g.fill.stops.iter().all(|stop| stop.color == green))));
        assert!(items.iter().any(|i| matches!(i, DisplayItem::FillRect { rect, color: Color::WHITE, .. } if *rect == tree.nodes[hidden].border_box)));
        assert!(!items.iter().any(|i| matches!(i, DisplayItem::FillRect { color, .. } if *color == red)));
    }
    let marker_color = Color::rgb(240, 140, 10);
    let mut resources = SoftwareResources::default();
    resources.images.insert(background, RgbaFramebuffer::new(1, 1, Color::rgb(255, 128, 255)));
    resources.images.insert(marker, RgbaFramebuffer::new(1, 1, marker_color));
    let expected = rasterize_display_list(&full, &resources);
    let actual = rasterize_display_list(&win.list, &resources);
    assert_eq!(expected.pixel(99, 99), Color::rgb(128, 128, 255));
    assert_eq!(expected.pixel(88, 5), marker_color);
    assert_eq!(expected.pixel(95, 4), rule_color);
    assert_eq!(actual.rgba.len(), expected.rgba.len());
    assert_eq!(actual.rgba.iter().zip(&expected.rgba).position(|(a, b)| a != b), None, "first differing RGBA byte");
}

#[test]
fn skips_node_contents_exempts_table_rows_blocks_text_clip_and_ignores_skipped_3d() {
    use crate::{build_display_list_windowed, hit_test, hit_test_indexed, PaintIndex};
    use makepad_web_css::LengthOrAuto;
    use makepad_web_layout::LayoutNodeId;

    let viewport = Size::new(200., 200.);
    let mut table_style = block();
    table_style.box_style.display = Display::Table;
    let mut row_style = ComputedStyle::default();
    row_style.box_style.display = Display::TableRow;
    row_style.box_style.ext.get_or_insert_with(Default::default)
        .set_extra(PropId::ContentVisibility, Some("hidden".into()));
    let mut cell_style = ComputedStyle::default();
    cell_style.box_style.display = Display::TableCell;
    cell_style.box_style.width = LengthOrAuto::px(40.);
    cell_style.box_style.height = LengthOrAuto::px(40.);
    cell_style.box_style.paint_mut().background_color = Color::rgb(0, 128, 0);

    let mut clip_text = block();
    clip_text.box_style.width = LengthOrAuto::px(80.);
    clip_text.box_style.height = LengthOrAuto::px(30.);
    clip_text.box_style.paint_mut().background_color = Color::rgb(200, 0, 0);
    let ext = clip_text.box_style.ext.get_or_insert_with(Default::default);
    ext.set_extra(PropId::BackgroundClip, Some("text".into()));
    ext.set_extra(PropId::ContentVisibility, Some("hidden".into()));

    let mut hidden_3d_host = block();
    hidden_3d_host.box_style.width = LengthOrAuto::px(50.);
    hidden_3d_host.box_style.height = LengthOrAuto::px(20.);
    hidden_3d_host.box_style.ext.get_or_insert_with(Default::default)
        .set_extra(PropId::ContentVisibility, Some("hidden".into()));
    let mut child_3d = block();
    child_3d.box_style.width = LengthOrAuto::px(20.);
    child_3d.box_style.height = LengthOrAuto::px(20.);
    child_3d.box_style.ext.get_or_insert_with(Default::default)
        .set_extra(PropId::Transform, Some("rotateX(45deg)".into()));

    let root = LayoutInputNode::element(1, "div", block(), vec![
        LayoutInputNode::element(2, "table", table_style, vec![
            LayoutInputNode::element(3, "tr", row_style, vec![
                LayoutInputNode::element(4, "td", cell_style, vec![]),
            ]),
        ]),
        LayoutInputNode::element(5, "div", clip_text, vec![LayoutInputNode::text(6, "hidden")]),
        LayoutInputNode::element(7, "div", hidden_3d_host, vec![
            LayoutInputNode::element(8, "div", child_3d, vec![]),
        ]),
    ]);
    let tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);
    assert!(!index.has_3d(), "skipped 3D descendant must not trigger page-wide 3D fallback");
    let cell_pt = Point::new(10., 10.);
    assert_eq!(hit_test(&tree, cell_pt).map(|h| h.node), Some(LayoutNodeId(4)));
    assert_eq!(hit_test_indexed(&tree, &index, cell_pt).map(|h| h.node), Some(LayoutNodeId(4)));
    let full = build_display_list(&tree, viewport);
    let win = build_display_list_windowed(&tree, &index, viewport, Size::ZERO);
    for list in [&full, &win.list] {
        assert!(list.items.iter().any(|i| matches!(i, DisplayItem::FillRect { color, .. } if *color == Color::rgb(0, 128, 0))),
            "table-row content-visibility:hidden must not suppress cell paint");
        assert!(!list.items.iter().any(|i| matches!(i, DisplayItem::PushMask { .. })),
            "background-clip:text on skipped box must not emit text mask");
    }
}

#[test]
fn anchored_box_follows_its_scrolled_anchor_and_hides_when_the_anchor_is_clipped() {
    use makepad_web_css::{LengthOrAuto, Overflow, Position, PropId};
    use makepad_web_layout::LayoutNodeId;

    let sized = |width, height, props: &[(PropId, &str)]| {
        let mut style = block();
        style.box_style.width = LengthOrAuto::px(width);
        style.box_style.height = LengthOrAuto::px(height);
        for &(id, value) in props {
            style.box_style.ext.get_or_insert_with(Default::default).set_extra(id, Some(value.into()));
        }
        style
    };
    let mut scroller = sized(100., 50., &[]);
    scroller.box_style.overflow_x = Overflow::Hidden;
    scroller.box_style.overflow_y = Overflow::Hidden;
    let mut target = sized(10., 10., &[(PropId::PositionAnchor, "--a"), (PropId::PositionArea, "bottom")]);
    target.box_style.position = Position::Absolute;
    let root = LayoutInputNode::element(1, "div", sized(100., 200., &[]), vec![
        LayoutInputNode::element(2, "div", scroller, vec![
            LayoutInputNode::element(3, "div", sized(20., 20., &[(PropId::AnchorName, "--a")]), vec![]),
            LayoutInputNode::element(4, "div", sized(20., 100., &[]), vec![]),
        ]),
        LayoutInputNode::element(5, "div", target, vec![]),
    ]);
    let mut tree = compute_layout(&root, Size::new(100., 200.), &mut FixedTextMeasurer);
    let index = tree.index_of(LayoutNodeId(5)).unwrap();
    for (scroll, moved, hidden) in [(0., 0., false), (10., -10., false), (30., -30., true)] {
        tree.set_scroll_offset(LayoutNodeId(2), Point::new(0., scroll));
        assert_eq!(crate::effects::sticky_offset(&tree, index), Point::new(0., moved), "scroll {scroll}");
        assert_eq!(crate::anchor_scroll::hidden(&tree, index), hidden, "scroll {scroll}");
        // Geometry queries see the box where it is painted.
        assert_eq!(tree.bounding_client_rect(LayoutNodeId(5)).unwrap().y, tree.nodes[index].border_box.y + moved, "scroll {scroll}");
    }
}

/// The box is laid out below the scroller's edge, and painted once its anchor
/// has scrolled it up. It reads a second anchor, which scrolls with the default.
#[test]
fn a_windowed_list_paints_an_anchored_box_where_the_scroll_took_it() {
    use crate::{build_display_list_windowed, PaintIndex};
    use makepad_web_css::{LengthOrAuto, Overflow, Position, PropId};
    use makepad_web_layout::LayoutNodeId;

    let sized = |width, height, props: &[(PropId, &str)]| {
        let mut style = block();
        style.box_style.width = LengthOrAuto::px(width);
        style.box_style.height = LengthOrAuto::px(height);
        for &(id, value) in props {
            style.box_style.ext.get_or_insert_with(Default::default).set_extra(id, Some(value.into()));
        }
        style
    };
    let mut scroller = sized(100., 50., &[]);
    (scroller.box_style.overflow_x, scroller.box_style.overflow_y) = (Overflow::Hidden, Overflow::Hidden);
    scroller.box_style.position = Position::Relative;
    let mut target = sized(10., 10., &[(PropId::PositionAnchor, "--a"), (PropId::PositionArea, "bottom")]);
    target.box_style.position = Position::Absolute;
    target.box_style.paint_mut().background_color = Color::BLACK;
    let root = LayoutInputNode::element(1, "div", sized(100., 200., &[]), vec![
        LayoutInputNode::element(2, "div", scroller, vec![
            LayoutInputNode::element(3, "div", sized(20., 80., &[]), vec![]),
            LayoutInputNode::element(4, "div", sized(20., 20., &[(PropId::AnchorName, "--a")]), vec![]),
            LayoutInputNode::element(5, "div", sized(20., 100., &[]), vec![]),
            LayoutInputNode::element(6, "div", target, vec![]),
        ]),
    ]);
    let viewport = Size::new(100., 200.);
    let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);
    tree.set_scroll_offset(LayoutNodeId(2), Point::new(0., 70.));
    let list = build_display_list_windowed(&tree, &index, viewport, Size::ZERO).list;
    assert!(list.items.iter().any(|i| matches!(i, DisplayItem::FillRect { color: Color::BLACK, .. })), "{:?}", list.items);
}

#[test]
fn a_float_keeps_the_opacity_of_the_inline_around_it() {
    use crate::{build_display_list_windowed, PaintIndex};
    use makepad_web_css::{Float, LengthOrAuto};

    let mut span = ComputedStyle::default();
    span.box_style.display = Display::Inline;
    span.box_style.fx_mut().opacity = 0.5;
    let mut float = block();
    float.box_style.float = Float::Left;
    float.box_style.width = LengthOrAuto::px(10.);
    float.box_style.height = LengthOrAuto::px(10.);
    float.box_style.paint_mut().background_color = Color::BLACK;
    let root = LayoutInputNode::element(1, "div", block(), vec![
        LayoutInputNode::element(2, "span", span, vec![
            LayoutInputNode::element(3, "div", float, vec![]),
            LayoutInputNode::text(4, "text"),
        ]),
    ]);
    let tree = compute_layout(&root, Size::new(100., 50.), &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);
    for list in [build_display_list(&tree, tree.viewport), build_display_list_windowed(&tree, &index, tree.viewport, Size::ZERO).list] {
        let mut faded = 0;
        let seen = list.items.iter().find_map(|item| {
            match item {
                DisplayItem::PushOpacity(_) => faded += 1,
                DisplayItem::PopOpacity => faded -= 1,
                DisplayItem::FillRect { color: Color::BLACK, .. } => return Some(faded),
                _ => {}
            }
            None
        });
        assert_eq!(seen, Some(1));
    }
}

#[test]
fn zoom_translates_and_clips_in_layout_coordinates() {
    use makepad_web_css::{ClipPath, Edges, LengthOrAuto, LengthPercentage as L, TransformOp};
    let mut child = block();
    let b = &mut child.box_style;
    b.ext.get_or_insert_with(Default::default).set_extra(PropId::Zoom, Some("2".into()));
    b.width = LengthOrAuto::px(12.);
    b.height = LengthOrAuto::px(8.);
    b.paint_mut().background_color = Color::BLACK;
    b.fx_mut().transform.push(TransformOp::Translate(L::Px(3.), L::ZERO));
    b.fx_mut().clip_path = ClipPath::Inset {
        edges: Edges { left: L::Px(2.), right: L::Percent(25.), ..Default::default() },
        radii: Default::default(),
    };
    let root = LayoutInputNode::element(1, "div", block(), vec![LayoutInputNode::element(2, "div", child, vec![])]);
    let tree = compute_layout(&root, Size::new(40., 20.), &mut FixedTextMeasurer);
    let list = build_display_list(&tree, tree.viewport);
    let fb = crate::rasterize_display_list(&list, &crate::SoftwareResources::default());
    for x in 0..40 {
        assert_eq!(fb.pixel(x, 8) == Color::BLACK, (10..24).contains(&x), "x={x}");
    }
}
