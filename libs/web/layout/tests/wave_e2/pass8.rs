#![forbid(unsafe_code)]
//! Wave E2, pass 8: a mark leading the alef's own node, pairs whose pieces hold more than the
//! pair, out-of-flow placeholders before a pair, and a long custom marker down a column.

use super::*;
use makepad_web_css::Position;

const LAM: &str = "\u{0644}";
const ALEF: &str = "\u{0627}";
const BEH: &str = "\u{0628}";
const ACUTE: &str = "\u{0301}";
const SHY: &str = "\u{00AD}";
const ZWJ: &str = "\u{200D}";

fn rtl(width: f32) -> ComputedStyle {
    let mut s = block(width);
    Arc::make_mut(&mut s.inherited).direction = Direction::Rtl;
    s
}

fn span(f: &dyn Fn(&mut ComputedStyle)) -> ComputedStyle {
    let mut s = style(Display::Inline);
    f(&mut s);
    s
}

#[test]
fn a_mark_leading_the_alefs_node_joins_the_pair_group() {
    // `ل<span>&#x301;ا</span>`: the acute and the alef are one shaped unit of the pair's group,
    // which the alef's run draws over both runs.
    let mut shaper = Shaper::default();
    let root = Node::element(1, "p", rtl(400.0), vec![Node::text(2, LAM),
        Node::element(3, "span", style(Display::Inline), vec![Node::text(4, &format!("{ACUTE}{ALEF}"))])]);
    let tree = layout(&root, &mut shaper);
    let got = lines(&tree);
    assert_eq!(got.len(), 1, "{got:?}");
    let shaped: Vec<Option<&str>> = got[0].iter().map(|r| r.1.as_deref()).collect();
    assert_eq!(shaped, [Some("\u{0644}\u{0301}\u{0627}"), Some("")], "one group: the alef's unit draws, the lam inks nothing: {got:?}");
    assert_eq!(got[0].iter().map(|r| r.2).sum::<f32>(), 13.0, "the group's one query (ligature 7, acute 6): {got:?}");
    assert_eq!(layout(&root, &mut Replay(shaper.cache)), tree, "relayout from the cache");
}

#[test]
fn a_pair_whose_piece_holds_more_than_the_alef_fits_and_breaks_with_its_own_widths() {
    // `ل&shy;اب` fits intact in 17px: the 7px ligature and the 10px beh.
    let text = format!("{LAM}{SHY}{ALEF}{BEH}");
    let got = lines(&layout(&Node::element(1, "p", rtl(17.0), vec![Node::text(2, &text)]), &mut Shaper::default()));
    assert_eq!(got.len(), 1, "intact: {got:?}");
    assert_eq!(got[0].iter().map(|r| r.2).sum::<f32>(), 17.0, "{got:?}");
    // At 16px the hyphen break is taken: the alef's piece is the final alef and the beh, 18.
    let got = lines(&layout(&Node::element(1, "p", rtl(16.0), vec![Node::text(2, &text)]), &mut Shaper::default()));
    assert_eq!(got.len(), 2, "broken: {got:?}");
    assert_eq!(got[1].iter().map(|r| r.2).sum::<f32>(), 18.0, "the separated letters' own advances: {got:?}");

    // Two nowrap spans `<span>ل</span><span>اب</span>` under `break-word` on a wide line: the
    // pair's group holds the lam and the alef, never the beh beside it.
    let mut p = rtl(400.0);
    Arc::make_mut(&mut p.inherited).overflow_wrap = OverflowWrap::BreakWord;
    let nowrap = || span(&|s| Arc::make_mut(&mut s.inherited).white_space = WhiteSpace::NoWrap);
    let root = Node::element(1, "p", p, vec![Node::element(2, "span", nowrap(), vec![Node::text(3, LAM)]),
        Node::element(4, "span", nowrap(), vec![Node::text(5, &format!("{ALEF}{BEH}"))])]);
    assert_eq!(lines(&layout(&root, &mut Shaper::default())),
        [[r(BEH, None, 10.0), r(ALEF, Some("\u{0644}\u{0627}"), 3.5), r(LAM, Some(""), 3.5)]]);
}

#[test]
fn an_out_of_flow_placeholder_before_a_pair_leaves_it_intact() {
    // An absolutely positioned inline right before `ل&shy;ا`: the pair still fits its 7px
    // ligature in 7px, unhyphenated.
    let abs = span(&|s| s.box_style.position = Position::Absolute);
    let root = Node::element(1, "p", rtl(7.0), vec![Node::element(2, "span", abs, vec![Node::text(3, "x")]),
        Node::text(4, &format!("{LAM}{SHY}{ALEF}"))]);
    let got = lines(&layout(&root, &mut Shaper::default()));
    assert_eq!(got.len(), 1, "one line: {got:?}");
    assert_eq!(got[0].iter().map(|r| r.2).sum::<f32>(), 7.0, "the pair's single advance: {got:?}");
    assert!(!got[0].iter().any(|r| r.0.contains(['-', '\u{2010}'])), "no hyphen: {got:?}");
}

#[test]
fn a_long_repeated_marker_keeps_each_clusters_joins_down_a_column() {
    // A custom marker of 24 behs down a sideways column: each cell joins as its place in the
    // marker says, the first shown (the logical last) final, the last shown initial.
    let n = 24;
    let mut s = vertical("sideways-rl", "mixed", 300.0, 24.0, false);
    Arc::make_mut(&mut s.inherited).white_space = WhiteSpace::NoWrap;
    (s.box_style.overflow_x, s.box_style.overflow_y) = (Overflow::Hidden, Overflow::Hidden);
    s.box_style.misc_mut().text_overflow = TextOverflow::Ellipsis;
    s.box_style.ext.get_or_insert_with(Default::default).text_overflow_str = Some(BEH.repeat(n));
    let tree = layout(&Node::element(1, "div", s, vec![Node::text(2, &"abcdefghij".repeat(8))]), &mut Shaper::default());
    let cells: Vec<Option<String>> = tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items).filter_map(|i| match i {
        LineItem::Text(t) if t.text == BEH => Some(t.shaping_text.as_deref().map(str::to_owned)),
        _ => None,
    }).collect();
    let expect: Vec<Option<String>> = (0..n).map(|i| Some(match i {
        0 => format!("{ZWJ}{BEH}"),
        _ if i + 1 == n => format!("{BEH}{ZWJ}"),
        _ => format!("{ZWJ}{BEH}{ZWJ}"),
    })).collect();
    assert_eq!(cells, expect, "marker cells");
}
