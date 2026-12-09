#![forbid(unsafe_code)]

use crate::{compute_layout, LayoutInputNode, LineBox, LineItem, PaintableTree, TextFragment};
use makepad_web_css::{
    ComputedStyle, Direction, Display, LineClamp, Overflow, PropId, TextAlign, TextOverflow, TextTransform,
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
fn first_line_wraps_line_zero_with_first_line_font_and_rest_normal() {
    let mut style = block();
    let mut inline = style.clone();
    inline.box_style.display = Display::Inline;
    let mut pseudo = style.clone();
    let fl = Arc::make_mut(&mut pseudo.inherited);
    fl.font_size = 20.0;
    fl.text_transform = TextTransform::Uppercase;
    fl.color = Color::WHITE;
    pseudo.box_style.background_color = Color::BLACK;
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
    assert_eq!(render("文字").nodes[0].lines.len(), 2, "relax a wholly unbreakable CJK paragraph");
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
    style.box_style.text_overflow = TextOverflow::Ellipsis;
    style.box_style.overflow_y = Overflow::Hidden;
    assert!(clips_inline_axis(&style));
    style.box_style.overflow_y = Overflow::Visible;
    style.box_style.overflow_x = Overflow::Hidden;
    assert!(!clips_inline_axis(&style));
    let mut ctx = Ctx {
        fonts: Default::default(),
        measurer: &mut FixedTextMeasurer,
        viewport: Size::new(30., 40.),
        clamp: Default::default(),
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
    style.box_style.std_line_clamp = Some(LineClamp {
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
    rtl.box_style.std_line_clamp = Some(LineClamp { lines: Some(2), ellipsis: Some("…".into()) });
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
