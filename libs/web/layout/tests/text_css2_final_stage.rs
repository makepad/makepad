#![forbid(unsafe_code)]

use makepad_web_css::{ComputedStyle, Direction, Display, LengthOrAuto, LengthPercentage, PropId, TextAlign, WhiteSpace};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Size};
use std::sync::Arc;

fn style(display: Display) -> ComputedStyle {
    let mut s = ComputedStyle::default();
    s.box_style.display = display;
    Arc::make_mut(&mut s.inherited).font_size = 16.0;
    s
}

fn layout(s: ComputedStyle, children: Vec<LayoutInputNode>, width: f32) -> PaintableTree {
    compute_layout(&LayoutInputNode::element(1, "div", s, children),
        Size::new(width, 200.), &mut FixedTextMeasurer)
}

fn cell(id: u32) -> LayoutInputNode {
    let mut s = style(Display::TableCell);
    s.box_style.width = LengthOrAuto::px(30.);
    s.box_style.height = LengthOrAuto::px(20.);
    LayoutInputNode::element(id, "div", s, vec![])
}

#[test]
fn caption_side_bottom_positions_below_table_grid() {
    let mut cap = style(Display::TableCaption);
    cap.box_style.height = LengthOrAuto::px(8.);
    let top = LayoutInputNode::element(2, "div", cap.clone(), vec![]);
    let ext = Arc::make_mut(&mut cap.inherited).ext.get_or_insert_with(Default::default);
    Arc::make_mut(ext).set_extra(PropId::CaptionSide, Some("bottom".into()));
    cap.box_style.margin.top = LengthOrAuto::px(3.);
    let bottom = LayoutInputNode::element(3, "div", cap, vec![]);
    let mut table = style(Display::Table);
    table.box_style.padding.bottom = LengthPercentage::Px(4.);
    let t = layout(table, vec![bottom, cell(4), top], 100.);
    let rect = |id| t.find(LayoutNodeId(id)).unwrap().border_box;
    assert_eq!(rect(2).bottom(), rect(4).y);
    assert_eq!(rect(3).y, rect(4).bottom() + 7.);
    assert_eq!(rect(1).bottom(), rect(3).bottom());
}

#[test]
fn anonymous_table_box_generation_wraps_orphan_cells_and_rows() {
    let row = LayoutInputNode::element(5, "div", style(Display::TableRow), vec![cell(6)]);
    let t = layout(style(Display::Block), vec![cell(2), LayoutInputNode::text(3, " \n"), cell(4), row], 100.);
    let rect = |id| t.find(LayoutNodeId(id)).unwrap().border_box;
    assert_eq!(rect(4).x, rect(2).right());
    assert_eq!(rect(4).y, rect(2).y);
    assert_eq!(rect(6).x, rect(2).x);
    assert_eq!(rect(6).y, rect(2).bottom());
}

#[test]
fn text_autospace_inserts_eighth_em_between_cjk_and_latin_not_across_break() {
    let mut root = style(Display::Block);
    let inherited = Arc::make_mut(&mut root.inherited);
    inherited.font_size = 20.;
    let ext = inherited.ext.get_or_insert_with(Default::default);
    Arc::make_mut(ext).set_extra(PropId::TextAutospace, Some("normal".into()));
    let mut inline = root.clone();
    inline.box_style.display = Display::Inline;
    Arc::make_mut(&mut inline.inherited).font_size = 10.;
    let render = |width| layout(root.clone(), vec![
        LayoutInputNode::text(2, "A"),
        LayoutInputNode::element(3, "span", inline.clone(), vec![LayoutInputNode::text(4, "水")]),
        LayoutInputNode::text(5, "Z")], width);
    let wide = render(100.);
    let runs: Vec<_> = wide.nodes[0].lines[0].items.iter()
        .filter_map(|i| if let LineItem::Text(t) = i { Some(t.rect) } else { None }).collect();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[1].x - runs[0].right(), 1.25);
    assert_eq!(runs[2].x - runs[1].right(), 1.25);
    let narrow = render(runs[0].width.max(runs[1].width) + 1.);
    assert_eq!(narrow.nodes[0].lines.len(), 3);
    for line in &narrow.nodes[0].lines {
        assert!(line.items.iter().any(|i| matches!(i, LineItem::Text(t) if t.rect.x == line.rect.x)));
    }
}

#[test]
fn pre_wrap_center_align_ignores_unconditionally_hung_spaces() {
    let mut s = style(Display::Block);
    let inh = Arc::make_mut(&mut s.inherited);
    inh.font_size = 10.;
    inh.white_space = WhiteSpace::PreWrap;
    inh.text_align = TextAlign::Center;
    let render = |text| layout(s.clone(), vec![LayoutInputNode::text(2, text)], 25.);
    let origin = |t: &PaintableTree| match &t.nodes[0].lines[0].items[0] {
        LineItem::Text(run) => run.rect.x,
        _ => panic!("missing first text run"),
    };
    assert_eq!(origin(&render("XX   XXX")), origin(&render("XX")));
    assert!(origin(&render("XX ")) < origin(&render("XX")));
    assert_eq!(origin(&render("XX    ")), 0.);
}

#[test]
fn bidi_inline_box_draws_start_end_borders_on_logical_ends() {
    let mut s = style(Display::Inline);
    Arc::make_mut(&mut s.inherited).direction = Direction::Rtl;
    s.box_style.paint_mut().border_style = [makepad_web_types::BorderStyle::Solid; 4];
    s.box_style.border_width.left = 3.;
    s.box_style.border_width.right = 5.;
    let t = layout(style(Display::Block), vec![LayoutInputNode::element(2, "span", s,
        vec![LayoutInputNode::text(3, "אבג דהו")])], 45.);
    let mut slices = t.nodes[0].lines.iter().flat_map(|l| l.items.iter()).filter_map(|item| {
        if let LineItem::InlineBox { node, .. } = item { Some(t.nodes[*node].style.box_style.border_width) }
        else { None }
    });
    let first = slices.next().unwrap();
    let last = slices.next().unwrap();
    assert_eq!((first.left, first.right, last.left, last.right), (0., 5., 3., 0.));
    assert!(slices.next().is_none());
}

#[test]
fn lowercase_final_sigma_uses_cased_neighbors_across_inlines() {
    let mut root = style(Display::Block);
    Arc::make_mut(&mut root.inherited).text_transform = makepad_web_css::TextTransform::Lowercase;
    let mut inline = root.clone();
    inline.box_style.display = Display::Inline;
    let t = layout(root, vec![LayoutInputNode::text(2, "Ο"),
        LayoutInputNode::element(3, "span", inline, vec![LayoutInputNode::text(4, "Σ Σ ΟΣ")]),
        LayoutInputNode::text(5, "́Α")], 180.);
    let text: String = t.nodes[0].lines[0].items.iter().filter_map(|i| match i {
        LineItem::Text(t) => Some(t.text.as_str()), _ => None,
    }).collect();
    assert_eq!(text, "ος σ οσ́α");
}

#[test]
fn hyphenate_limit_lines_restricts_consecutive_discretionary_breaks() {
    let render = |limit: &str, marker: &str| {
        let mut s = style(Display::Block);
        let ext = Arc::make_mut(&mut s.inherited).ext.get_or_insert_with(Default::default);
        Arc::make_mut(ext).set_extra(PropId::HyphenateLimitLines, Some(limit.into()));
        Arc::make_mut(ext).set_extra(PropId::HyphenateCharacter, Some(format!("\"{marker}\"")));
        let t = layout(s, vec![LayoutInputNode::text(2, "ab\u{ad}cd\u{ad}ef\u{ad}gh")], 31.);
        t.nodes[0].lines.iter().map(|l| l.items.iter().filter_map(|i| match i {
            LineItem::Text(t) => Some(t.text.as_str()), _ => None,
        }).collect::<String>()).collect::<Vec<_>>()
    };
    assert_eq!(render("1", "-"), ["ab-", "cdefgh"]);
    assert_eq!(render("0", ""), ["abcdefgh"]);
    assert_eq!(render("2", ""), ["ab", "cd", "efgh"]);
}

#[test]
fn separated_empty_cells_hide_decoration_and_retain_geometry() {
    use makepad_web_types::{BorderStyle, Color};
    let mut s = style(Display::TableCell);
    s.box_style.width = LengthOrAuto::px(30.);
    s.box_style.paint_mut().background_color = Color::rgb(128, 0, 0);
    s.box_style.paint_mut().border_style = [BorderStyle::Solid; 4];
    s.box_style.border_width.left = 3.;
    let ext = Arc::make_mut(&mut s.inherited).ext.get_or_insert_with(Default::default);
    Arc::make_mut(ext).set_extra(PropId::EmptyCells, Some("hide".into()));
    let empty = LayoutInputNode::element(2, "td", s.clone(), vec![LayoutInputNode::text(3, " \n")]);
    let other = LayoutInputNode::element(4, "td", s, vec![LayoutInputNode::text(5, "a")]);
    let t = layout(style(Display::Table), vec![empty, other], 100.);
    let empty = t.find(LayoutNodeId(2)).unwrap();
    let other = t.find(LayoutNodeId(4)).unwrap();
    assert_eq!(empty.style.box_style.paint.background_color, Color::TRANSPARENT);
    assert_eq!(empty.style.box_style.paint.border_style, [BorderStyle::None; 4]);
    assert_eq!(empty.border_box.width, other.border_box.width);
    assert_eq!(other.style.box_style.paint.background_color, Color::rgb(128, 0, 0));
    assert_eq!(other.style.box_style.paint.border_style, [BorderStyle::Solid; 4]);
}

#[test]
fn an_isolate_keeps_its_side_of_the_right_to_left_text_before_it() {
    let mut isolate = style(Display::Inline);
    let ext = isolate.box_style.ext.get_or_insert_with(Default::default);
    ext.set_extra(PropId::UnicodeBidi, Some("isolate".into()));
    let t = layout(style(Display::Block), vec![LayoutInputNode::text(2, "אבג"),
        LayoutInputNode::element(3, "bdi", isolate, vec![LayoutInputNode::text(4, "+")])], 200.);
    let mut runs: Vec<_> = t.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .filter_map(|i| if let LineItem::Text(t) = i { Some((t.rect.x, t.text.clone())) } else { None }).collect();
    runs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let text: String = runs.iter().map(|r| r.1.as_str()).collect();
    assert_eq!(text, "גבא+", "the line reads left to right with the isolate last");
}
