#![forbid(unsafe_code)]
//! Wave E2: glyphs of a projected column turn (or stand upright) in their physical cells, and
//! shadows, decorations, `background-clip: text` masks and both paint walks share that geometry.
//! Ahem's `p` inks only below its baseline and `É` only above it, so a pixel tells the turn.

use makepad_web_css::{BackgroundImage, ComputedStyle, WritingMode, Display, Gradient, GradientShape, GradientStopSpec, LengthOrAuto,
    LineHeight, MaskStyle, PropId, TextDecorationLine, TextShadow};
use makepad_web_layout::{compute_layout, LayoutInputNode as Node, LayoutNodeId, LineItem, MarkerInput, PaintableTree, TextFragment};
use makepad_web_paint::{build_display_list, build_display_list_windowed, rasterize_display_list, AhemTextMeasurer, PaintIndex,
    RgbaFramebuffer, SoftwareResources};
use makepad_web_types::{Color, DisplayItem, DisplayList, FontSpec, Point, Rect, Size, TextDecoration, TextMeasurer, TextRunRef};
use std::sync::Arc;

#[path = "paint_wave_e2_orientation/pass6.rs"]
mod pass6;
#[path = "paint_wave_e2_orientation/pass8.rs"]
mod pass8;
#[path = "paint_wave_e2_orientation/pass10.rs"]
mod pass10;

const BLUE: Color = Color::rgb(0, 0, 255);
const RED: Color = Color::rgb(255, 0, 0);

/// An Ahem `size`px box with a `size`px line height and the inherited properties `ext`.
fn style(display: Display, size: f32, ext: &[(PropId, &str)]) -> ComputedStyle {
    let mut s = ComputedStyle::default();
    s.box_style.display = display;
    let inh = Arc::make_mut(&mut s.inherited);
    (inh.font_size, inh.color, inh.font_family, inh.line_height) = (size, Color::BLACK, FontSpec::families_from_strs(&["Ahem"]), LineHeight::Px(size));
    for (prop, value) in ext {
        Arc::make_mut(inh.ext.get_or_insert_with(Default::default)).set_extra(*prop, Some((*value).into()));
    }
    s
}

fn sized(mut s: ComputedStyle, w: f32, h: f32) -> ComputedStyle {
    (s.box_style.width, s.box_style.height) = (LengthOrAuto::px(w), LengthOrAuto::px(h));
    s
}

fn column(mode: &str, orient: &str, w: f32, h: f32) -> ComputedStyle {
    sized(style(Display::Block, 20.0, &[(PropId::WritingMode, mode), (PropId::TextOrientation, orient)]), w, h)
}

fn clip_text(s: &mut ComputedStyle) {
    s.box_style.paint_mut().background_color = BLUE;
    s.box_style.ext.get_or_insert_with(Default::default).bg_clips_css = Some(vec!["text"]);
    Arc::make_mut(&mut s.inherited).color = Color::TRANSPARENT;
}

/// Lays `node` out as the only child of a horizontal page, so its own size holds.
fn layout(node: Node) -> PaintableTree {
    compute_layout(&Node::element(100, "body", style(Display::Block, 20.0, &[]), vec![node]), Size::new(100.0, 100.0), &mut AhemTextMeasurer)
}

/// The full and the windowed display list of `tree`.
fn lists(tree: &PaintableTree) -> [DisplayList; 2] {
    [build_display_list(tree, tree.viewport), build_display_list_windowed(tree, &PaintIndex::build(tree), tree.viewport, Size::ZERO).list]
}

fn raster(list: &DisplayList) -> RgbaFramebuffer {
    rasterize_display_list(list, &SoftwareResources::default())
}

fn fragment<'t>(tree: &'t PaintableTree, text: &str) -> &'t TextFragment {
    tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .find_map(|i| match i { LineItem::Text(t) if t.text == text => Some(t), _ => None }).expect(text)
}

/// Each text run with the transform it is drawn under, in list order.
fn runs(list: &DisplayList) -> Vec<(Option<[f32; 6]>, TextRunRef<'_>)> {
    let mut stack: Vec<[f32; 6]> = Vec::new();
    let mut out = Vec::new();
    for item in &list.items {
        match item {
            DisplayItem::PushTransform(m) => stack.push(*m),
            DisplayItem::PopTransform => assert!(stack.pop().is_some(), "a pop without its push"),
            _ => if let Some(run) = list.text_run_of(item) { out.push((stack.last().copied(), run)) },
        }
    }
    assert!(stack.is_empty(), "every transform is popped");
    out
}

/// The run of `text` in `color`: its transform, local position and decoration.
fn run_of(list: &DisplayList, text: &str, color: Color) -> (Option<[f32; 6]>, Point, f32, makepad_web_types::TextDecoration) {
    runs(list).into_iter().find(|(_, run)| run.text == text && run.color == color)
        .map(|(m, run)| (m, run.pos, run.max_width, run.decoration)).unwrap_or_else(|| panic!("no {text:?} run in {color:?}"))
}

#[test]
fn fullwidth_opening_inks_the_right_half_of_its_natural_box() {
    let tree = layout(Node::element(1, "div", style(Display::Block, 20., &[]), vec![Node::text(2, "）（")]));
    let open = fragment(&tree, "（");
    assert_eq!((open.rect.x, open.rect.width), (20., 10.));
    for list in lists(&tree) {
        let (_, pos, width, _) = run_of(&list, "（", Color::BLACK);
        assert_eq!((pos.x, width), (10., 20.));
    }
}

/// The order of text, transform and filter items: what the two paint walks must agree on.
fn shape(list: &DisplayList) -> Vec<String> {
    list.items.iter().filter_map(|item| match item {
        DisplayItem::TextRun { span, pos, .. } => Some(format!("{}@{},{}", list.text(*span), pos.x, pos.y)),
        DisplayItem::PushTransform(m) => Some(format!("{m:?}")),
        DisplayItem::PopTransform => Some(")".into()),
        DisplayItem::PushFilter(filter) => Some(format!("filter {:?}", filter.bounds)),
        DisplayItem::PopFilter => Some("/filter".into()),
        _ => None,
    }).collect()
}

fn dark(c: Color) -> bool {
    c.r < 60 && c.g < 60 && c.b < 60
}

fn light(c: Color) -> bool {
    c.r > 200 && c.g > 200 && c.b > 200
}

/// The texts each `background-clip: text` mask draws, mask by mask.
fn mask_texts(list: &DisplayList) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut open = false;
    for item in &list.items {
        match item {
            DisplayItem::MaskSource { .. } => { open = true; out.push(Vec::new()); }
            DisplayItem::PopMask => open = false,
            DisplayItem::TextRun { span, .. } if open => out.last_mut().unwrap().push(list.text(*span).to_owned()),
            _ => {}
        }
    }
    out
}

#[test]
fn oriented_text_shadows_decorations_and_masks_share_physical_geometry() {
    // A 40px vertical-rl box whose overline reaches a 10px span's text, with a sharp physical
    // shadow and a blurred one. Mixed lines align on the central baseline, so the span's cell
    // sits in the middle of the 20px strut.
    let mut root = column("vertical-rl", "mixed", 40.0, 100.0);
    root.box_style.paint_mut().text_decoration_line = TextDecorationLine { overline: true, ..Default::default() };
    let mut span = style(Display::Inline, 10.0, &[]);
    Arc::make_mut(&mut span.inherited).text_shadow = vec![TextShadow { x: 3.0, y: 5.0, blur: 0.0, color: Some(RED) },
        TextShadow { x: -2.0, y: 0.0, blur: 4.0, color: Some(Color::rgb(0, 160, 0)) }].into();
    let tree = layout(Node::element(1, "div", root, vec![Node::element(2, "span", span, vec![Node::text(3, "p\u{C9}")])]));
    let (p, e) = (fragment(&tree, "p"), fragment(&tree, "\u{C9}"));
    assert_eq!((p.rect, e.rect), (Rect::new(25.0, 0.0, 10.0, 10.0), Rect::new(25.0, 10.0, 10.0, 10.0)), "one cell per cluster, centered in the strut");
    assert_eq!((p.baseline_from_over, p.natural_horizontal_advance), (16.0, 10.0));
    let [full, windowed] = lists(&tree);
    assert_eq!(shape(&full), shape(&windowed), "the full and windowed walks emit the same text items in the same order");

    // Foreground: the local 10 × 10 run lands on the cell, turned clockwise about its right edge.
    let (m, pos, max_width, _) = run_of(&full, "p", Color::BLACK);
    assert_eq!((m, pos, max_width), (Some([0.0, 1.0, -1.0, 0.0, 35.0, 0.0]), Point::ZERO, 10.0));
    // The sharp shadow moves the cell by its physical offset before the glyph turns.
    assert_eq!(run_of(&full, "p", RED).0, Some([0.0, 1.0, -1.0, 0.0, 38.0, 5.0]));
    // The blurred copies of both cells share one layer that holds their physical ink.
    let filters: Vec<Rect> = full.items.iter().filter_map(|i| match i { DisplayItem::PushFilter(filter) => Some(filter.bounds), _ => None }).collect();
    assert_eq!(filters.len(), 1, "one layer per blurred shadow and block");
    let ink = Rect::new(23.0, 0.0, 10.0, 20.0);
    assert!(filters[0].x <= ink.x - 4.0 && filters[0].right() >= ink.right() + 4.0 && filters[0].bottom() >= ink.bottom() + 4.0,
        "the layer covers the shifted, blurred cells: {:?}", filters[0]);
    // The ancestor's overline stays on its own em box's over edge, the column's right side, along each cell.
    let overlines: Vec<_> = runs(&full).into_iter()
        .filter(|(_, run)| run.text == " " && run.decoration.overline && run.font.size_px == 20.0).map(|(m, _)| m).collect();
    assert_eq!(overlines, [Some([0.0, 1.0, -1.0, 0.0, 40.0, 0.0]), Some([0.0, 1.0, -1.0, 0.0, 40.0, 10.0])]);

    // Pixels: p inks the left fifth of its cell, É the right four fifths of its own.
    for list in [&full, &windowed] {
        let fb = raster(list);
        // The blurred green copies sit 2px left of the glyphs: probe clear of them, or for "not ink".
        assert!(dark(fb.pixel(26, 2)), "p's descender, turned: {:?}", fb.pixel(26, 2));
        assert!(light(fb.pixel(32, 2)), "no ink in the rest of p's cell: {:?}", fb.pixel(32, 2));
        assert!(!dark(fb.pixel(34, 9)), "no unturned descender along the cell's bottom: {:?}", fb.pixel(34, 9));
        assert!(dark(fb.pixel(32, 15)) && !dark(fb.pixel(26, 15)), "É's ascender, turned: {:?}", fb.pixel(26, 15));
        let red = fb.pixel(29, 7);
        assert!(red.r > 150 && red.g < 100 && red.b < 100, "p's shadow, 3px right and 5px down: {red:?}");
        assert!(dark(fb.pixel(39, 1)), "the overline on the column's over edge: {:?}", fb.pixel(39, 1));
    }
}

#[test]
fn sideways_lr_turns_counterclockwise_and_mixed_stands_cjk_upright() {
    // sideways-lr: the line-over side is left and the inline axis runs up from the bottom.
    let tree = layout(Node::element(1, "div", column("sideways-lr", "mixed", 20.0, 100.0), vec![Node::text(2, "p")]));
    assert_eq!(fragment(&tree, "p").rect, Rect::new(0.0, 80.0, 20.0, 20.0));
    let [full, windowed] = lists(&tree);
    assert_eq!(shape(&full), shape(&windowed));
    assert_eq!(run_of(&full, "p", Color::BLACK).0, Some([0.0, -1.0, 1.0, 0.0, 0.0, 100.0]));
    let fb = raster(&full);
    assert!(dark(fb.pixel(18, 90)) && light(fb.pixel(5, 90)), "p's descender on the right of its cell");

    // Mixed: the CJK unit stands upright, centered in its cell; the ASCII one turns clockwise.
    let tree = layout(Node::element(1, "div", column("vertical-rl", "mixed", 20.0, 100.0), vec![Node::text(2, "\u{4E2D}p")]));
    let cjk = fragment(&tree, "\u{4E2D}");
    let [full, windowed] = lists(&tree);
    assert_eq!(shape(&full), shape(&windowed));
    assert_eq!(run_of(&full, "\u{4E2D}", Color::BLACK).0, None);
    assert_eq!(run_of(&full, "\u{4E2D}", Color::BLACK).1, Point::new(cjk.rect.x, cjk.rect.y));
    assert_eq!(run_of(&full, "p", Color::BLACK).0, Some([0.0, 1.0, -1.0, 0.0, 20.0, 20.0]));

    // Upright: p stands, its descender at the bottom of its cell; an underline still runs along the column.
    let mut upright = column("vertical-rl", "upright", 20.0, 100.0);
    upright.box_style.paint_mut().text_decoration_line = TextDecorationLine { underline: true, ..Default::default() };
    let tree = layout(Node::element(1, "div", upright, vec![Node::text(2, "p")]));
    let [full, _] = lists(&tree);
    let (m, pos, _, decoration) = run_of(&full, "p", Color::BLACK);
    assert_eq!((m, pos, decoration.underline), (None, Point::ZERO, false), "the glyph stands, undecorated");
    let underline = runs(&full).into_iter().find(|(_, run)| run.text == " " && run.decoration.underline);
    assert_eq!(underline.map(|u| u.0), Some(Some([0.0, 1.0, -1.0, 0.0, 20.0, 0.0])), "the underline turns with the column");
    let fb = raster(&full);
    assert!(dark(fb.pixel(10, 18)) && light(fb.pixel(10, 5)), "p upright: ink below its baseline only: {:?}", fb.pixel(10, 5));
    assert!(dark(fb.pixel(1, 5)), "the underline on the column's line-under side: {:?}", fb.pixel(1, 5));
}

#[test]
fn vertical_table_cell_turns_its_text() {
    // A vertical-rl cell in a horizontal table is an orthogonal flow: its text turns like a column's.
    let cell = Node::element(4, "td", style(Display::TableCell, 20.0, &[(PropId::WritingMode, "vertical-rl")]), vec![Node::text(5, "p")]);
    let row = Node::element(3, "tr", style(Display::TableRow, 20.0, &[]), vec![cell]);
    let tree = layout(Node::element(1, "table", style(Display::Table, 20.0, &[]), vec![row]));
    let p = fragment(&tree, "p");
    assert_eq!(p.projected_mode, Some(WritingMode::VerticalRl));
    let [full, windowed] = lists(&tree);
    assert_eq!(shape(&full), shape(&windowed));
    let (m, pos, ..) = run_of(&full, "p", Color::BLACK);
    assert_eq!((m, pos), (Some([0.0, 1.0, -1.0, 0.0, p.rect.right(), p.rect.y]), Point::ZERO), "the run turns about its cell");
}

#[test]
fn background_clip_text_masks_follow_turned_glyphs_markers_and_inline_owners() {
    // A block mask: the blue background shows only through p's turned descender, the cell's left strip.
    let mut block = column("vertical-rl", "mixed", 20.0, 60.0);
    clip_text(&mut block);
    let tree = layout(Node::element(1, "div", block, vec![Node::text(2, "p")]));
    let [full, windowed] = lists(&tree);
    assert_eq!(shape(&full), shape(&windowed));
    assert_eq!(mask_texts(&full), [["p"]]);
    let fb = raster(&full);
    assert_eq!(fb.pixel(2, 10), BLUE, "the mask follows the turned glyph");
    assert!(fb.pixel(12, 18) != BLUE && fb.pixel(12, 10) != BLUE, "no unturned mask");

    // An inline mask in a column takes only the text inside its own box, whatever the physical x.
    let mut a = style(Display::Inline, 20.0, &[]);
    clip_text(&mut a);
    let tree = layout(Node::element(1, "div", column("vertical-rl", "mixed", 20.0, 60.0), vec![
        Node::element(2, "span", a, vec![Node::text(3, "p")]), Node::element(4, "span", style(Display::Inline, 20.0, &[]), vec![Node::text(5, "X")])]));
    let [full, _] = lists(&tree);
    assert_eq!(mask_texts(&full), [["p"]], "the next sibling's text is not in the first box's mask");
    assert_eq!(raster(&full).pixel(2, 10), BLUE);

    // A list item's marker joins its mask through the same placement.
    let mut item = sized(style(Display::ListItem, 20.0, &[]), 60.0, 20.0);
    clip_text(&mut item);
    item.box_style.padding.left = makepad_web_css::LengthPercentage::Px(30.0);
    let mut li = Node::element(1, "li", item, vec![Node::text(2, "X")]);
    if let Node::Element { marker, .. } = &mut li {
        *marker = Some(Box::new(MarkerInput { text: "p".into(), style: None, from_content: true }));
    }
    let tree = layout(li);
    let [full, windowed] = lists(&tree);
    assert_eq!(shape(&full), shape(&windowed));
    assert_eq!(mask_texts(&full), [["p", "X"]], "marker first, then the content");
    assert_eq!(tree.nodes[1].marker().map(|m| m.projected_mode), Some(None), "a marker is never projected");
}

/// The texts drawn inside each opacity group, group by group.
fn opacity_texts(list: &DisplayList) -> Vec<Vec<String>> {
    let (mut out, mut depth): (Vec<Vec<String>>, usize) = (Vec::new(), 0);
    for item in &list.items {
        match item {
            DisplayItem::PushOpacity(_) => { depth += 1; if depth == 1 { out.push(Vec::new()); } }
            DisplayItem::PopOpacity => depth -= 1,
            DisplayItem::TextRun { span, .. } if depth > 0 => out.last_mut().unwrap().push(list.text(*span).to_owned()),
            _ => {}
        }
    }
    out
}

#[test]
fn a_split_lam_alef_draws_once_across_both_cells_in_rows_and_columns() {
    let content = || vec![Node::text(2, "\u{0639}"), Node::element(3, "span", style(Display::Inline, 20.0, &[]), vec![Node::text(4, "\u{0644}")]),
        Node::text(5, "\u{0627}")];
    // Every run that inks the lam: one, drawn by the alef's run over both boxes.
    let drawn = |list: &DisplayList| -> Vec<(Option<[f32; 6]>, String, Point, f32)> {
        runs(list).into_iter().filter(|(_, run)| run.text.contains('\u{0644}'))
            .map(|(m, run)| (m, run.text.to_owned(), run.pos, run.max_width)).collect()
    };
    let tree = layout(Node::element(1, "div", sized(style(Display::Block, 20.0, &[]), 100.0, 20.0), content()));
    let (alef, lam) = (fragment(&tree, "\u{0627}"), fragment(&tree, "\u{0644}"));
    assert_eq!((lam.shaping_text.as_deref(), lam.rect.x, alef.shaping_advance), (Some(""), alef.rect.right(), alef.rect.width + lam.rect.width));
    for list in lists(&tree) {
        assert_eq!(drawn(&list), [(None, "\u{200D}\u{0644}\u{0627}".to_string(), Point::new(alef.rect.x, alef.rect.y), alef.shaping_advance)], "a row");
    }
    // Columns: the run turns on the alef's cell and runs on over the lam's, down in sideways-rl
    // from the cell's top, up in sideways-lr from its bottom.
    for (mode, turn) in [("sideways-rl", [0.0, 1.0, -1.0, 0.0, 20.0, 0.0]), ("sideways-lr", [0.0, -1.0, 1.0, 0.0, 0.0, 0.0])] {
        let tree = layout(Node::element(1, "div", column(mode, "mixed", 20.0, 100.0), content()));
        let (alef, lam) = (fragment(&tree, "\u{0627}"), fragment(&tree, "\u{0644}"));
        let a = alef.rect;
        let m = if mode == "sideways-rl" { [turn[0], turn[1], turn[2], turn[3], a.right(), a.y] } else { [turn[0], turn[1], turn[2], turn[3], a.x, a.bottom()] };
        assert_eq!(alef.shaping_advance, a.height + lam.rect.height, "{mode}");
        for list in lists(&tree) {
            assert_eq!(drawn(&list), [(Some(m), "\u{200D}\u{0644}\u{0627}".to_string(), Point::ZERO, alef.shaping_advance)], "{mode}");
        }
    }
}

#[test]
fn upright_decorations_are_transparent_runs_over_the_whole_cell() {
    // Letter-spacing makes every upright cell but the line's last taller than one Ahem space.
    let mut upright = column("vertical-rl", "upright", 20.0, 100.0);
    upright.box_style.paint_mut().text_decoration_line = TextDecorationLine { underline: true, ..Default::default() };
    Arc::make_mut(&mut upright.inherited).letter_spacing = 10.0;
    let tree = layout(Node::element(1, "div", upright, vec![Node::text(2, "p\u{C9}")]));
    let cell = fragment(&tree, "p").rect;
    assert!(cell.height > 20.0, "{cell:?}");
    let [full, windowed] = lists(&tree);
    assert_eq!(shape(&full), shape(&windowed));
    let underline = runs(&full).into_iter()
        .find(|(m, run)| run.text == " " && run.decoration.underline && m.is_some_and(|m| m[5] == cell.y))
        .map(|(_, run)| (run.max_width, run.color, run.decoration.color));
    assert_eq!(underline, Some((cell.height, Color::TRANSPARENT, Color::BLACK)), "a transparent space inked in the glyph colour");
    let fb = raster(&full);
    assert!(dark(fb.pixel(1, (cell.bottom() - 3.0) as u32)), "the underline reaches the cell's end: {:?}", fb.pixel(1, (cell.bottom() - 3.0) as u32));
}

#[test]
fn inline_boxes_end_along_the_column_for_masks_and_effect_groups() {
    // An outer box holding an inner one, then a sibling: the outer's mask and opacity group take
    // the outer's and the inner's text, never the sibling's, down a column or up one.
    for mode in ["vertical-rl", "sideways-lr"] {
        let content = |outer: ComputedStyle| vec![
            Node::element(2, "span", outer, vec![Node::text(3, "p"), Node::element(4, "b", style(Display::Inline, 20.0, &[]), vec![Node::text(5, "X")])]),
            Node::element(6, "span", style(Display::Inline, 20.0, &[]), vec![Node::text(7, "Z")])];
        let mut masked = style(Display::Inline, 20.0, &[]);
        clip_text(&mut masked);
        let tree = layout(Node::element(1, "div", column(mode, "mixed", 20.0, 100.0), content(masked)));
        let [full, windowed] = lists(&tree);
        assert_eq!(shape(&full), shape(&windowed), "{mode}");
        assert_eq!(mask_texts(&full), [["p", "X"]], "{mode}: the sibling's text is not in the outer box's mask");
        let mut faded = style(Display::Inline, 20.0, &[]);
        faded.box_style.fx_mut().opacity = 0.5;
        let tree = layout(Node::element(1, "div", column(mode, "mixed", 20.0, 100.0), content(faded)));
        for list in lists(&tree) {
            assert_eq!(opacity_texts(&list), [["p", "X"]], "{mode}: the sibling paints outside the outer box's group");
        }
    }
}

#[test]
fn small_hyphen_minus_turns_in_mixed_while_its_neighbours_stand() {
    let tree = layout(Node::element(1, "div", column("vertical-rl", "mixed", 20.0, 100.0), vec![Node::text(2, "\u{FE62}\u{FE63}\u{FE64}")]));
    let [full, _] = lists(&tree);
    let turned = |c: &str| run_of(&full, c, Color::BLACK).0.is_some();
    assert_eq!((turned("\u{FE62}"), turned("\u{FE63}"), turned("\u{FE64}")), (false, true, false), "UAX #50: U+FE63 is R, its neighbours U");
    let tree = layout(Node::element(1, "div", column("vertical-rl", "mixed", 20.0, 100.0), vec![Node::text(2, "\u{2619}\u{261A}\u{261F}\u{2620}")]));
    let [full, _] = lists(&tree);
    let turned = |c: &str| run_of(&full, c, Color::BLACK).0.is_some();
    assert_eq!([turned("\u{2619}"), turned("\u{261A}"), turned("\u{261F}"), turned("\u{2620}")], [false, true, true, false],
        "UAX #50: the pointing hands U+261A..U+261F are R between upright symbols");
}

/// Opacity groups and text runs in list order: `(` opens a group, `)` closes one.
fn nesting(list: &DisplayList) -> String {
    list.items.iter().filter_map(|item| match item {
        DisplayItem::PushOpacity(_) => Some("(".to_owned()),
        DisplayItem::PopOpacity => Some(")".to_owned()),
        DisplayItem::TextRun { span, .. } => Some(list.text(*span).to_owned()),
        _ => None,
    }).collect()
}

fn faded() -> ComputedStyle {
    let mut s = style(Display::Inline, 20.0, &[]);
    s.box_style.fx_mut().opacity = 0.5;
    s
}

#[test]
fn inline_effect_groups_follow_ancestry_and_nest() {
    let row = || sized(style(Display::Block, 20.0, &[]), 100.0, 20.0);
    // A faded box inside a faded box: the inner group nests in the outer one, the sibling is outside both.
    let tree = layout(Node::element(1, "div", row(), vec![
        Node::element(2, "span", faded(), vec![Node::text(3, "X"), Node::element(4, "b", faded(), vec![Node::text(5, "X")])]),
        Node::text(6, "X")]));
    for list in lists(&tree) {
        assert_eq!(nesting(&list), "(X(X))X", "the inner effect keeps its own group");
        let fb = raster(&list);
        let (outer, inner, plain) = (fb.pixel(10, 10), fb.pixel(30, 10), fb.pixel(50, 10));
        assert!((120..=136).contains(&outer.r) && (184..=200).contains(&inner.r) && dark(plain), "50%, 25% and full ink: {outer:?} {inner:?} {plain:?}");
    }
    // The outer box's last child ends within half a pixel of the box's own end: still inside the group.
    let mut tiny = style(Display::Inline, 0.4, &[]);
    Arc::make_mut(&mut tiny.inherited).line_height = LineHeight::Px(20.0);
    let tree = layout(Node::element(1, "div", row(), vec![
        Node::element(2, "span", faded(), vec![Node::text(3, "X"), Node::element(4, "b", tiny, vec![Node::text(5, "X")])]), Node::text(6, "X")]));
    for list in lists(&tree) {
        assert_eq!(nesting(&list), "(XX)X", "a fractional last child stays in its parent's group");
    }
    // A sibling pulled back over the faded box is not inside it: it inks fully where they overlap.
    let mut back = style(Display::Inline, 20.0, &[]);
    back.box_style.margin.left = LengthOrAuto::px(-10.0);
    let tree = layout(Node::element(1, "div", row(), vec![Node::element(2, "span", faded(), vec![Node::text(3, "X")]),
        Node::element(4, "span", back, vec![Node::text(5, "X")])]));
    for list in lists(&tree) {
        assert_eq!(nesting(&list), "(X)X", "an overlapping sibling paints after the group");
        assert!(dark(raster(&list).pixel(15, 10)), "the sibling's ink over the faded box: {:?}", raster(&list).pixel(15, 10));
    }
}

#[test]
fn a_mask_sliced_over_columns_stitches_its_fragments_along_the_inline_axis() {
    let stop = |color| GradientStopSpec { color, pos: None, hint: None };
    let fade = BackgroundImage::Gradient(Gradient { shape: GradientShape::Linear { angle_deg: 180.0 }, repeating: false,
        stops: vec![stop(Color::BLACK), stop(Color::TRANSPARENT)] });
    for mode in ["vertical-rl", "sideways-lr"] {
        let mut masked = style(Display::Inline, 20.0, &[]);
        masked.box_style.fx_mut().mask = Some(Arc::new(MaskStyle { images: vec![fade.clone()], ..Default::default() }));
        let tree = layout(Node::element(1, "div", column(mode, "mixed", 40.0, 40.0), vec![Node::element(2, "span", masked, vec![Node::text(3, "XX XX")])]));
        let span = tree.index_of(LayoutNodeId(2)).unwrap();
        let frags: Vec<Rect> = tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items).filter_map(|i| match i {
            LineItem::InlineBox { node, rect } if *node == span => Some(*rect),
            _ => None,
        }).collect();
        assert_eq!(frags.len(), 2, "{mode}: one fragment per column: {frags:?}");
        let total = frags[0].height + frags[1].height;
        // Down the columns from the first fragment's top; up them from its bottom in sideways-lr.
        let expect: Vec<Rect> = if mode == "sideways-lr" {
            vec![Rect::new(frags[0].x, frags[0].bottom() - total, frags[0].width, total),
                Rect::new(frags[1].x, frags[1].bottom() + frags[0].height - total, frags[1].width, total)]
        } else {
            vec![Rect::new(frags[0].x, frags[0].y, frags[0].width, total), Rect::new(frags[1].x, frags[1].y - frags[0].height, frags[1].width, total)]
        };
        for list in lists(&tree) {
            let tiles: Vec<Rect> = list.items.iter().filter_map(|i| match i { DisplayItem::FillGradient(g) => Some(g.tile), _ => None }).collect();
            assert_eq!(tiles, expect, "{mode}: each fragment's mask is its slice of one box laid along the column");
        }
    }
}

#[test]
fn propagated_decorations_skip_continuations_and_span_the_joint_extent() {
    let mut deco = sized(style(Display::Block, 20.0, &[]), 100.0, 20.0);
    deco.box_style.paint_mut().text_decoration_line = TextDecorationLine { underline: true, ..Default::default() };
    let span = |id, text| Node::element(id, "span", style(Display::Inline, 20.0, &[]), vec![Node::text(id + 1, text)]);
    // The lam's span continues the block alef's ligature; then the span's alef heads the block lam's.
    for content in [vec![Node::text(2, "\u{0639}"), span(3, "\u{0644}"), Node::text(5, "\u{0627}")],
        vec![Node::text(2, "\u{0639}\u{0644}"), span(3, "\u{0627}")]] {
        let tree = layout(Node::element(1, "div", deco.clone(), content));
        let (alef, lam) = (fragment(&tree, "\u{0627}"), fragment(&tree, "\u{0644}"));
        assert_eq!((lam.shaping_text.as_deref(), alef.shaping_advance), (Some(""), alef.rect.width + lam.rect.width));
        for list in lists(&tree) {
            let underlines: Vec<(f32, f32)> = runs(&list).into_iter().filter(|(_, run)| run.decoration.underline)
                .map(|(_, run)| (run.pos.x, run.max_width)).collect();
            assert!(underlines.contains(&(alef.rect.x, alef.shaping_advance)), "the head underlines the pair: {underlines:?}");
            assert!(!underlines.iter().any(|&(x, _)| x == lam.rect.x), "the continuation adds none: {underlines:?}");
        }
    }
}

#[test]
fn a_transparent_space_draws_its_decoration_whatever_its_advance() {
    // Letter-spacing of -1em leaves Ahem's space no advance; the run still underlines its max width.
    let font = FontSpec { families: FontSpec::families_from_strs(&["Ahem"]), size_px: 20.0, weight: 400, italic: false, letter_spacing: -20.0, word_spacing: 0.0 };
    assert_eq!(AhemTextMeasurer.measure_width(&font, " "), 0.0, "a zero-advance space");
    let decoration = TextDecoration { underline: true, color: Color::BLACK, thickness: Some(2.0), ..Default::default() };
    let mut list = DisplayList::new(Size::new(100.0, 40.0), Size::ZERO, Color::WHITE);
    list.push_text_run(Point::new(10.0, 0.0), 50.0, " ", &font, Color::TRANSPARENT, decoration);
    let fb = raster(&list);
    let y = (0..40).find(|&y| dark(fb.pixel(30, y))).expect("an underline");
    assert!(dark(fb.pixel(11, y)) && dark(fb.pixel(58, y)) && light(fb.pixel(8, y)) && light(fb.pixel(62, y)), "it spans exactly the max width");
}
