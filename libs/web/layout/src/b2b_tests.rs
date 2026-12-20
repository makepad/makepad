#![forbid(unsafe_code)]

use crate::{compute_layout, LayoutInputNode, LayoutNodeId, LineBox, LineItem, PaintableTree, TextFragment};
use makepad_web_css::{
    AlignItems, ComputedStyle, Direction, Display, Float, LengthOrAuto, LineClamp, Overflow, PropId, TextAlign, TextOverflow, TextTransform,
    WhiteSpace, WordBreak,
};
use makepad_web_types::{Color, FixedTextMeasurer, Rect, Size};
use std::sync::Arc;

fn block() -> ComputedStyle {
    let mut s = ComputedStyle::default();
    s.box_style.display = Display::Block;
    Arc::make_mut(&mut s.inherited).font_size = 10.0;
    s
}

fn layout(style: ComputedStyle, children: Vec<LayoutInputNode>, width: f32) -> PaintableTree {
    let node = LayoutInputNode::element(1, "div", style, children);
    compute_layout(&node, Size::new(width, 120.0), &mut FixedTextMeasurer)
}

fn runs(line: &LineBox) -> impl Iterator<Item = &TextFragment> {
    line.items.iter().filter_map(|item| match item {
        LineItem::Text(t) => Some(t),
        _ => None,
    })
}

fn text(line: &LineBox) -> String {
    runs(line).map(|t| t.text.as_str()).collect()
}

fn extra(style: &mut ComputedStyle, prop: PropId, value: &str) {
    if prop.is_inherited() {
        let inh = Arc::make_mut(&mut style.inherited);
        Arc::make_mut(inh.ext.get_or_insert_with(Default::default)).set_extra(prop, Some(value.into()));
    } else {
        style
            .box_style
            .ext
            .get_or_insert_with(Default::default)
            .set_extra(prop, Some(value.into()));
    }
}

#[test]
fn paint_containment_limits_descendant_scroll_overflow_to_the_clip_margin() {
    let mut scroller = block();
    scroller.box_style.overflow_x = Overflow::Auto;
    scroller.box_style.overflow_y = Overflow::Auto;
    scroller.box_style.height = LengthOrAuto::px(100.);
    let mut contained = block();
    contained.box_style.height = LengthOrAuto::px(100.);
    extra(&mut contained, PropId::Contain, "paint");
    extra(&mut contained, PropId::OverflowClipMargin, "10px");
    let mut child = block();
    child.box_style.width = LengthOrAuto::px(200.);
    child.box_style.height = LengthOrAuto::px(200.);
    let parent = LayoutInputNode::element(2, "div", contained, vec![LayoutInputNode::element(3, "div", child, vec![])]);
    let tree = layout(scroller, vec![parent], 100.);
    assert_eq!(tree.root().unwrap().scroll_size(), Size::new(110., 110.));
}

#[test]
fn controls_share_layout_labels_until_the_painted_state_changes() {
    use makepad_web_types::FormControlKind;
    let value = Arc::new(FormControlKind::Button { label: "Submit".into(), pressed: false });
    let mut button = LayoutInputNode::element(2, "button", block(), vec![]);
    if let LayoutInputNode::Element { replaced, .. } = &mut button {
        replaced.content = Some(crate::PaintContent::Form(Arc::clone(&value)));
    }
    let mut tree = layout(block(), vec![button], 100.);
    let i = tree.index_of(LayoutNodeId(2)).unwrap();
    let crate::PaintContent::Form(control) = &mut tree.nodes[i].content else { panic!("button") };
    assert!(Arc::ptr_eq(control, &value));
    let FormControlKind::Button { pressed, .. } = Arc::make_mut(control) else { panic!("button") };
    *pressed = true;
    assert!(matches!(value.as_ref(), FormControlKind::Button { pressed: false, .. }));
    assert!(matches!(control.as_ref(), FormControlKind::Button { pressed: true, .. }));
}

#[test]
fn plain_listbox_keeps_its_replaced_intrinsic_size() {
    let mut style = block();
    style.box_style.paint_mut().appearance_none = true;
    style.box_style.ext.get_or_insert_with(Default::default).select_listbox = true;
    extra(&mut style, PropId::Contain, "size");
    extra(&mut style, PropId::ContainIntrinsicWidth, "55px");
    extra(&mut style, PropId::ContainIntrinsicHeight, "66px");
    let mut select = LayoutInputNode::element(2, "select", style, vec![]);
    if let LayoutInputNode::Element { replaced, .. } = &mut select {
        replaced.content = Some(crate::PaintContent::Form(makepad_web_types::FormControlKind::Select { selected_label: String::new() }.into()));
    }
    let tree = layout(block(), vec![select], 100.);
    let menu = tree.find(LayoutNodeId(2)).unwrap();
    assert_eq!((menu.content_box.width, menu.content_box.height), (55., 66.));
}

#[test]
fn plain_select_uses_the_selected_text_as_its_line() {
    let mut style = block();
    style.box_style.display = Display::InlineBlock;
    style.box_style.paint_mut().appearance_none = true;
    let mut select = LayoutInputNode::element(2, "select", style, vec![]);
    if let LayoutInputNode::Element { replaced, .. } = &mut select {
        replaced.content = Some(crate::PaintContent::Form(makepad_web_types::FormControlKind::Select { selected_label: "abc".into() }.into()));
    }
    let tree = layout(block(), vec![select], 100.);
    let menu = tree.find(LayoutNodeId(2)).unwrap();
    assert_eq!(menu.content_box.width, 18.);
    assert_eq!(text(&menu.lines[0]), "abc");
    assert_eq!(menu.lines[0].baseline, tree.nodes[0].lines[0].baseline);
}

#[test]
fn base_button_sizes_to_its_label_and_uses_the_text_baseline() {
    let mut style = block();
    style.box_style.display = Display::InlineFlex;
    style.box_style.paint_mut().appearance_none = true;
    extra(&mut style, PropId::Appearance, "base");
    let mut input = LayoutInputNode::element(2, "input", style, vec![]);
    if let LayoutInputNode::Element { replaced, .. } = &mut input {
        replaced.content = Some(crate::PaintContent::Form(makepad_web_types::FormControlKind::Button { label: "send".into(), pressed: false }.into()));
    }
    let tree = layout(block(), vec![input], 100.);
    let button = tree.find(LayoutNodeId(2)).unwrap();
    assert_eq!(button.content_box.width, 24.);
    assert_eq!(text(&button.lines[0]), "send");
    assert_eq!(button.lines[0].baseline, tree.nodes[0].lines[0].baseline);
}

#[test]
fn absolute_exclusion_wraps_in_document_order_and_respects_wrap_through() {
    let scene = |flow: &str, through: &str| {
        let mut ex = block();
        ex.box_style.position = makepad_web_css::Position::Absolute;
        ex.box_style.width = LengthOrAuto::px(30.);
        ex.box_style.height = LengthOrAuto::px(18.);
        ex.box_style.pos_mut().inset.left = LengthOrAuto::px(20.);
        ex.box_style.pos_mut().inset.top = LengthOrAuto::px(0.);
        extra(&mut ex, PropId::WrapFlow, flow);
        let mut text = block();
        extra(&mut text, PropId::WrapThrough, through);
        let content = LayoutInputNode::element(2, "div", text, vec![LayoutInputNode::text(3, "aa bbb")]);
        let avoid = LayoutInputNode::element(4, "div", ex, vec![]);
        layout(block(), vec![content, avoid], 120.)
    };
    for (flow, through, x, y) in [("clear", "wrap", 0., 18.), ("end", "wrap", 50., 0.),
        ("maximum", "wrap", 50., 0.), ("start", "wrap", 0., 0.), ("both", "none", 0., 0.)] {
        let tree = scene(flow, through);
        let line = &tree.find(LayoutNodeId(2)).unwrap().lines[0];
        assert_eq!((line.rect.x, line.rect.y), (x, y), "{flow}");
    }
    let tree = scene("both", "wrap");
    let lines = &tree.find(LayoutNodeId(2)).unwrap().lines;
    assert_eq!(lines.len(), 2);
    assert_eq!((lines[0].rect.x, lines[1].rect.x, lines[0].rect.y, lines[1].rect.y), (0., 50., 0., 0.));
}

#[test]
fn first_line_wraps_line_zero_with_first_line_font_and_rest_normal() {
    let mut style = block();
    let mut inline = style.clone();
    inline.box_style.display = Display::Inline;
    let mut pseudo = style.clone();
    let fl = Arc::make_mut(&mut pseudo.inherited);
    fl.font_size = 20.0;
    fl.text_transform = TextTransform::Uppercase;
    fl.color = Color::WHITE;
    pseudo.box_style.paint_mut().background_color = Color::BLACK;
    style.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(pseudo));
    let span = LayoutInputNode::element(3, "span", inline, vec![LayoutInputNode::text(4, "ßa bb cc")]);
    let tree = layout(style.clone(), vec![span], 38.0);
    let lines = &tree.nodes[0].lines;
    assert_eq!(lines.len(), 2);
    assert_eq!((text(&lines[0]), text(&lines[1])), ("SSA".into(), "bb cc".into()));
    assert_eq!((lines[0].rect.height, lines[1].rect.height), (24.0, 12.0));
    let first = runs(&lines[0]).next().unwrap();
    let rest = runs(&lines[1]).next().unwrap();
    assert_eq!((tree.fragment_font(first).size_px, first.color), (20.0, Color::WHITE));
    assert_eq!((tree.fragment_font(rest).size_px, rest.color), (10.0, Color::BLACK));
    assert!(matches!(lines[0].items[0], LineItem::InlineBox { node, rect }
        if tree.nodes[node].id == Some(crate::LayoutNodeId(3)) && rect.width == 36.0));
    let tree = layout(style, vec![LayoutInputNode::text(2, "ab\u{ad}cd")], 38.0);
    let lines = &tree.nodes[0].lines;
    assert_eq!((text(&lines[0]), text(&lines[1])), ("AB‐".into(), "cd".into()));
}

#[test]
fn first_line_discard_inner_restores_carried_fonts_after_a_forced_break() {
    let mut style = block();
    Arc::make_mut(&mut style.inherited).white_space = WhiteSpace::PreWrap;
    let mut inline = style.clone();
    inline.box_style.display = Display::Inline;
    let mut first = style.clone();
    Arc::make_mut(&mut first.inherited).font_size = 20.0;
    style.box_style.ext.get_or_insert_with(Default::default).first_line = Some(Arc::new(first));
    extra(&mut style, PropId::WhiteSpaceTrim, "discard-inner");
    let span = LayoutInputNode::element(2, "span", inline, vec![LayoutInputNode::text(3, "\n\n\nA\nb")]);
    let tree = layout(style, vec![span], 100.0);
    let lines = &tree.nodes[0].lines;
    assert_eq!(lines.len(), 2);
    for (line, expected, size, height) in [(&lines[0], "A", 20., 24.), (&lines[1], "b", 10., 12.)] {
        assert_eq!(text(line), expected);
        assert_eq!(tree.fragment_font(runs(line).next().unwrap()).size_px, size);
        assert_eq!(line.rect.height, height, "carried inline strut for {expected}");
    }
}

#[test]
fn plaintext_ignores_an_unmatched_pdi_before_the_first_strong_character() {
    let mut style = block();
    extra(&mut style, PropId::UnicodeBidi, "plaintext");
    let tree = layout(style, vec![LayoutInputNode::text(2, "\u{2069}אב")], 60.);
    let line = &tree.nodes[0].lines[0];
    assert_eq!(text(line), "בא");
    assert_eq!(runs(line).last().unwrap().rect.right(), 60.);
}

#[test]
fn language_tailoring_ignores_scripts_inside_bcp47_extensions() {
    for (tag, cjk) in [("ja-x-test", true), ("en-x-jpan", false), ("x-jpan", false)] {
        let breaks_before_wave_dash = crate::line_break::break_opportunities_for_lang(
            "字〜字", Some("normal"), WordBreak::Normal, Some(tag),
        ).any(|offset| offset == "字".len());
        assert_eq!(breaks_before_wave_dash, cjk, "{tag}");
    }
    let mut style = block();
    let font = Arc::make_mut(&mut style.inherited);
    font.text_transform = TextTransform::Uppercase;
    Arc::make_mut(font.ext.get_or_insert_with(Default::default)).lang = Some("tr-x-test".into());
    let tree = layout(style, vec![LayoutInputNode::text(2, "i")], 100.);
    assert_eq!(text(&tree.nodes[0].lines[0]), "İ");
}

#[test]
fn unicode_bidi_isolate_override_and_plaintext_paragraph_direction() {
    let mut s = block();
    Arc::make_mut(&mut s.inherited).white_space = WhiteSpace::Pre;
    extra(&mut s, PropId::UnicodeBidi, "plaintext");
    let mut inline = s.clone();
    inline.box_style.display = Display::Inline;
    Arc::make_mut(&mut inline.inherited).direction = Direction::Rtl;
    extra(&mut inline, PropId::UnicodeBidi, "isolate-override");
    let tree = layout(
        s,
        vec![
            LayoutInputNode::element(2, "span", inline, vec![LayoutInputNode::text(3, "abc")]),
            LayoutInputNode::text(4, "X\nאב!\n123"),
        ],
        60.0,
    );
    let lines = &tree.nodes[0].lines;
    assert_eq!((text(&lines[0]), text(&lines[1])), ("cbaX".into(), "!בא".into()));
    assert_eq!(runs(&lines[0]).next().unwrap().rect.x, 0.0);
    assert_eq!(runs(&lines[1]).last().unwrap().rect.right(), 60.0);
    let neutral = runs(&lines[2]).next().unwrap();
    assert_eq!((neutral.text.as_str(), neutral.rect.right()), ("123", 60.0),
        "a neutral paragraph keeps the preceding RTL base while digits retain their order");
}

#[test]
fn text_transform_turkish_greek_dutch_tailoring_by_lang() {
    for (lang, transform, source, expected) in [
        ("tR-Latn-TR", TextTransform::Uppercase, "iki", "İKİ"),
        ("az", TextTransform::Lowercase, "I İ I\u{307}", "ı i i"),
        ("el-GR", TextTransform::Uppercase, "νεράιδα ή", "ΝΕΡΑΪΔΑ Ή"),
        ("nl-NL", TextTransform::Capitalize, "een ijsbeer", "Een IJsbeer"),
        ("lt", TextTransform::Lowercase, "J\u{301}", "j\u{307}\u{301}"),
    ] {
        let mut style = block();
        let inh = Arc::make_mut(&mut style.inherited);
        inh.text_transform = transform;
        Arc::make_mut(inh.ext.get_or_insert_with(Default::default)).lang = Some(lang.into());
        let tree = layout(style, vec![LayoutInputNode::text(2, source)], 300.0);
        assert_eq!(text(&tree.nodes[0].lines[0]), expected, "{lang}");
    }
}

#[test]
fn line_break_ja_vs_zh_loose_normal_strict_rules() {
    for tag in ["ja", "ZH-Hant", "ain-Kana"] {
        let offsets = |mode| {
            crate::line_break::break_opportunities_for_lang("字〜字・字", Some(mode), WordBreak::Normal, Some(tag))
                .collect::<Vec<_>>()
        };
        assert!(offsets("loose").contains(&9));
        assert!(offsets("normal").contains(&3));
        assert!(!offsets("normal").contains(&9));
        assert!(!offsets("strict").contains(&3));
    }
    assert!(!crate::line_break::break_opportunities_for_lang(
        "字〜字",
        Some("normal"),
        WordBreak::Normal,
        Some("ja-Hang")
    )
    .any(|offset| offset == 3));

    let mut style = block();
    Arc::make_mut(&mut style.inherited).word_break = WordBreak::KeepAll;
    let render = |source| layout(style.clone(), vec![LayoutInputNode::text(2, source)], 6.);
    assert_eq!(render("文字").nodes[0].lines.len(), 1, "keep-all holds an unbreakable CJK run together, overflowing");
    assert_eq!(text(&render("文字 字").nodes[0].lines[0]), "文字", "keep words where ordinary breaks exist");
}

#[test]
fn pre_wrap_trailing_spaces_hang_and_align_in_ltr_and_rtl() {
    for (direction, expected) in [(Direction::Ltr, 42.0), (Direction::Rtl, 0.0)] {
        let mut style = block();
        let inh = Arc::make_mut(&mut style.inherited);
        (inh.white_space, inh.text_align, inh.direction) = (WhiteSpace::PreWrap, TextAlign::End, direction);
        let tree = layout(style, vec![LayoutInputNode::text(2, "abc    defghi")], 60.);
        let first = &tree.nodes[0].lines[0];
        let word = runs(first).find(|run| run.text.contains("abc")).unwrap();
        assert_eq!(word.rect.x, expected, "{direction:?}");
        assert_eq!(text(&tree.nodes[0].lines[1]), "defghi");
    }
}

#[test]
fn text_overflow_scroll_offset_and_vertical_writing_mode_ellipsis() {
    use crate::{
        bfc::Ctx,
        inline_segs::font_info,
        line_ellipsis::{apply_line_ellipsis, clips_inline_axis},
        paintable::{FragItem, FragText},
    };
    let mut style = block();
    extra(&mut style, PropId::WritingMode, "vertical-rl");
    style.box_style.misc_mut().text_overflow = TextOverflow::Ellipsis;
    style.box_style.overflow_y = Overflow::Hidden;
    assert!(clips_inline_axis(&style));
    style.box_style.overflow_y = Overflow::Visible;
    style.box_style.overflow_x = Overflow::Hidden;
    assert!(!clips_inline_axis(&style));
    let mut ctx = Ctx {
        frame: None, counter: Default::default(), fonts: Default::default(), named_scopes: Default::default(),
        measurer: &mut FixedTextMeasurer,
        viewport: Size::new(30., 40.),
        clamp: Default::default(),
        orthogonal_limit: None,
    };
    let font = font_info(&mut ctx, &style);
    for (scroll, expected) in [(0.0, "abcd…"), (12.0, "abcdefg")] {
        let mut items = vec![FragItem::Text(FragText {
            node: Some(crate::LayoutNodeId(5)),
            owner: None,
            rect: Rect::new(0., 0., 42., 10.),
            text: "abcdefg".into(),
            font_id: font.font_id,
            color: Color::BLACK,
            decoration: Default::default(),
            logical_idx: 0,
            rtl_visual: false,
            combined: false,
            trimmed: false,
        })];
        apply_line_ellipsis(
            &mut ctx,
            &style,
            true,
            true,
            Color::BLACK,
            scroll,
            (0., 30., 0., 42., 0.),
            8.,
            &font,
            &mut items,
            &[],
            &mut [],
            &mut Vec::new(),
        );
        let shown: String = items
            .iter()
            .filter_map(|item| match item {
                FragItem::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(shown, expected);
    }
}

#[test]
fn line_clamp_vertical_writing_mode_and_block_ellipsis_grapheme() {
    let mut style = block();
    extra(&mut style, PropId::WritingMode, "vertical-lr");
    Arc::make_mut(&mut style.inherited).white_space = WhiteSpace::Pre;
    style.box_style.misc_mut().std_line_clamp = Some(LineClamp {
        lines: Some(1),
        ellipsis: Some("a\u{301}".into()),
    });
    let tree = layout(style, vec![LayoutInputNode::text(2, "x\ny")], 90.);
    let lines = &tree.nodes[0].lines;
    assert_eq!(lines.len(), 1);
    assert_eq!(text(&lines[0]), "xa\u{301}");
    assert_eq!(runs(&lines[0]).last().unwrap().text, "a\u{301}");

    let mut rtl = block();
    extra(&mut rtl, PropId::UnicodeBidi, "plaintext");
    Arc::make_mut(&mut rtl.inherited).white_space = WhiteSpace::PreLine;
    rtl.box_style.misc_mut().std_line_clamp = Some(LineClamp { lines: Some(2), ellipsis: Some("…".into()) });
    let tree = layout(rtl, vec![LayoutInputNode::text(2, "one\nאב 123\nlast")], 90.);
    let clamped = &tree.nodes[0].lines[1];
    let marker = runs(clamped).find(|run| run.text == "…").unwrap();
    let first_text = runs(clamped).filter(|run| run.text != "…")
        .map(|run| run.rect.x).reduce(f32::min).unwrap();
    assert_eq!(marker.rect.right(), first_text, "the RTL paragraph puts its marker on the left");
}

#[test]
fn letter_spacing_combining_marks_and_bidi_boundaries() {
    let mut s = block();
    let mut inline = s.clone();
    inline.box_style.display = Display::Inline;
    Arc::make_mut(&mut inline.inherited).direction = Direction::Rtl;
    extra(&mut inline, PropId::UnicodeBidi, "isolate-override");
    let width = |spacing| {
        Arc::make_mut(&mut s.inherited).letter_spacing = spacing;
        Arc::make_mut(&mut inline.inherited).letter_spacing = spacing;
        let tree = layout(
            s.clone(),
            vec![
                LayoutInputNode::text(2, "x"),
                LayoutInputNode::element(3, "span", inline.clone(), vec![LayoutInputNode::text(4, "a\u{301}b")]),
            ],
            90.,
        );
        let line = &tree.nodes[0].lines[0];
        assert_eq!(text(line), "xba\u{301}");
        runs(line).last().unwrap().rect.right()
    };
    let mut width = width;
    assert_eq!(
        width(0.25) - width(0.0),
        0.5,
        "two inter-cluster gaps including the isolate boundary"
    );

    Arc::make_mut(&mut s.inherited).letter_spacing = 2.;
    let tree = layout(s, vec![LayoutInputNode::text(2, "اب اب")], 90.);
    for run in runs(&tree.nodes[0].lines[0]) {
        let font = tree.fragment_font(run);
        if run.text == " " {
            assert_ne!(font.letter_spacing, 0., "word separators retain tracking");
        } else {
            assert_eq!(font.letter_spacing, 0., "cursive glyphs retain their connections");
        }
    }
}

#[test]
fn block_steps_round_the_outer_box_and_expose_the_used_margins() {
    for (height, margin, expected) in [(0., 25., 50.), (30., 10., 50.), (50., 0., 50.), (82., 9., 100.)] {
        let mut container = block();
        container.box_style.display = Display::FlowRoot;
        let mut child = block();
        child.box_style.height = LengthOrAuto::px(height);
        extra(&mut child, PropId::BlockStepSize, "50px");
        let tree = layout(container, vec![LayoutInputNode::element(2, "div", child.clone(), vec![])], 100.);
        let rect = tree.border_box(LayoutNodeId(2)).unwrap();
        assert_eq!((rect.y, rect.height), (margin, height));
        assert_eq!(tree.border_box(LayoutNodeId(1)).unwrap().height, expected);
        for key in ["margin-top", "margin-bottom"] {
            assert_eq!(makepad_web_css::serialize_computed_property(&child, Some(rect), Some(rect), tree.viewport, key),
                format!("{margin}px"));
        }
        child.box_style.display = Display::InlineBlock;
        assert_eq!(child.box_style.block_step_margins(height, 0., 0.), None);
    }
}

#[test]
fn block_step_avoids_floats_and_preserves_intrinsic_size() {
    let mut float = block();
    float.box_style.float = Float::Left;
    float.box_style.width = LengthOrAuto::px(30.);
    float.box_style.height = LengthOrAuto::px(40.);
    let mut child = block();
    child.box_style.width = LengthOrAuto::px(40.);
    child.box_style.height = LengthOrAuto::px(30.);
    extra(&mut child, PropId::BlockStepSize, "40px");
    extra(&mut child, PropId::BlockStepAlign, "end");
    let tree = layout(block(), vec![LayoutInputNode::element(2, "div", float, vec![]),
        LayoutInputNode::element(3, "div", child, vec![])], 100.);
    assert_eq!(tree.border_box(LayoutNodeId(3)), Some(Rect::new(30., 10., 40., 30.)));
}

#[test]
fn position_hint_only_captures_absolute_descendants() {
    use makepad_web_css::Position;
    let mut parent = block();
    parent.box_style.fx_mut().will_change.push("POSITION".into());
    parent.box_style.margin.left = LengthOrAuto::px(40.);
    let child = |id, position| {
        let mut style = block();
        style.box_style.position = position;
        style.box_style.pos_mut().inset.left = LengthOrAuto::px(7.);
        LayoutInputNode::element(id, "div", style, vec![])
    };
    let parent = LayoutInputNode::element(2, "div", parent,
        vec![child(3, Position::Absolute), child(4, Position::Fixed)]);
    let tree = layout(block(), vec![parent], 120.);
    assert_eq!(tree.border_box(LayoutNodeId(3)).unwrap().x, 47.);
    assert_eq!(tree.border_box(LayoutNodeId(4)).unwrap().x, 7.);
}

#[test]
fn stretch_width_in_a_vertical_container_ignores_adjoining_block_margins() {
    let mut vertical = block();
    extra(&mut vertical, PropId::WritingMode, "vertical-rl");
    let mut container = vertical.clone();
    container.box_style.width = LengthOrAuto::px(50.);
    container.box_style.height = LengthOrAuto::px(50.);
    for mode in ["horizontal-tb", "vertical-rl"] {
        let mut child = block();
        extra(&mut child, PropId::WritingMode, mode);
        child.box_style.width = LengthOrAuto::Stretch(None);
        child.box_style.height = LengthOrAuto::px(20.);
        child.box_style.margin.left = LengthOrAuto::px(7.);
        child.box_style.margin.right = LengthOrAuto::px(3.);
        let child = LayoutInputNode::element(3, "div", child, vec![]);
        let container = LayoutInputNode::element(2, "div", container.clone(), vec![child]);
        let tree = layout(vertical.clone(), vec![container], 200.);
        assert_eq!(tree.border_box(LayoutNodeId(3)).unwrap().width, 50., "{mode}");
    }
}

#[test]
fn stretch_width_limits_fill_the_band_beside_a_float() {
    let mut float = block();
    float.box_style.float = Float::Left;
    float.box_style.width = LengthOrAuto::px(100.);
    float.box_style.height = LengthOrAuto::px(75.);
    for is_min in [true, false] {
        let mut child = block();
        child.box_style.display = Display::FlowRoot;
        child.box_style.height = LengthOrAuto::px(25.);
        child.box_style.width = LengthOrAuto::px(if is_min { 0. } else { 1000. });
        let limits = child.box_style.limits_mut();
        if is_min { limits.min_width = LengthOrAuto::Stretch(None); }
        else { limits.max_width = LengthOrAuto::Stretch(None); }
        let children = vec![
            LayoutInputNode::element(2, "div", float.clone(), vec![]),
            LayoutInputNode::element(3, "div", child, vec![]),
        ];
        let tree = layout(block(), children, 200.);
        assert_eq!(tree.border_box(LayoutNodeId(3)).unwrap(), Rect::new(100., 0., 100., 25.), "min: {is_min}");
    }
}

#[test]
fn flex_item_with_only_a_ratio_takes_the_size_its_max_height_allows() {
    let mut row = block();
    row.box_style.display = Display::Flex;
    row.box_style.height = LengthOrAuto::px(200.);
    row.box_style.align_items = AlignItems::FlexStart;
    let mut svg = block();
    svg.box_style.limits_mut().max_height = LengthOrAuto::px(100.);
    let mut svg = LayoutInputNode::element(2, "svg", svg, vec![]);
    if let LayoutInputNode::Element { replaced, .. } = &mut svg {
        replaced.natural = Some(crate::NaturalDims { width: None, height: None, ratio: Some(1.0) });
    }
    let tree = layout(row, vec![svg], 300.);
    let item = tree.border_box(LayoutNodeId(2)).unwrap();
    assert_eq!((item.width, item.height), (100., 100.));
}

#[test]
fn partial_layout_keeps_the_used_parent_width_and_inherited_zoom() {
    let mut parent = block();
    parent.zoom_for_layout(4.);
    let mut wrapper = parent.anonymous_block();
    wrapper.box_style.width = LengthOrAuto::px(80.);
    let mut child = block();
    child.box_style.height = LengthOrAuto::px(10.);
    let tree = layout(wrapper, vec![LayoutInputNode::element(2, "div", child, vec![])], 100.);
    assert_eq!(tree.find(LayoutNodeId(2)).unwrap().content_box, Rect::new(0., 0., 80., 40.));
}

#[test]
fn nested_zoom_crosses_contents_and_stops_at_siblings() {
    let mut parent = block();
    parent.box_style.display = Display::Contents;
    extra(&mut parent, PropId::Zoom, "2");
    let mut child = block();
    extra(&mut child, PropId::Zoom, "1.5");
    child.box_style.width = LengthOrAuto::px(30.);
    child.box_style.height = LengthOrAuto::px(18.);
    Arc::make_mut(&mut child.inherited).line_height = makepad_web_css::LineHeight::Px(12.);
    let inner = LayoutInputNode::element(3, "div", child.clone(), vec![LayoutInputNode::text(4, "abc")]);
    let outer = LayoutInputNode::element(2, "div", parent, vec![inner]);
    let sibling = LayoutInputNode::element(5, "div", child, vec![]);
    let tree = layout(block(), vec![outer, sibling], 200.);
    let node = &tree.nodes[tree.index_of(LayoutNodeId(3)).unwrap()];
    assert_eq!(node.content_box, Rect::new(0., 0., 90., 54.));
    assert_eq!(node.lines[0].rect.height, 36.);
    assert_eq!(tree.fragment_font(runs(&node.lines[0]).next().unwrap()).size_px, 30.);
    assert_eq!(tree.nodes[tree.index_of(LayoutNodeId(5)).unwrap()].content_box, Rect::new(0., 54., 45., 27.));
}
