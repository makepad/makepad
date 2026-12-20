#![forbid(unsafe_code)]
//! Wave E2, pass 6: marks at a lam-alef's paint boundary, the pair's own group, equal fonts in
//! sibling spans, breaks taken inside a joined pair, single-edge ellipsis survivors, mixed and
//! projected custom markers, and content-sized floats in a vertical multicol.

use super::*;
use makepad_web_css::Float;

const LAM: &str = "\u{0644}";
const ALEF: &str = "\u{0627}";
const BEH: &str = "\u{0628}";
const FATHA: &str = "\u{064E}";
const ACUTE: &str = "\u{0301}";

fn rtl_block() -> ComputedStyle {
    let mut s = block(400.0);
    Arc::make_mut(&mut s.inherited).direction = Direction::Rtl;
    s
}

fn span(f: &dyn Fn(&mut ComputedStyle)) -> ComputedStyle {
    let mut s = style(Display::Inline);
    f(&mut s);
    s
}

fn clipped(mut s: ComputedStyle, width: f32) -> ComputedStyle {
    s.box_style.width = LengthOrAuto::px(width);
    Arc::make_mut(&mut s.inherited).white_space = WhiteSpace::NoWrap;
    (s.box_style.overflow_x, s.box_style.overflow_y) = (Overflow::Hidden, Overflow::Hidden);
    s.box_style.misc_mut().text_overflow = TextOverflow::Ellipsis;
    s
}

#[test]
fn marks_join_a_ligature_only_where_they_paint_like_it() {
    // `لا<span style="color:red">َ</span>`: the red mark after the alef draws itself; the pair
    // keeps its one 7px glyph.
    let red = span(&|s| Arc::make_mut(&mut s.inherited).color = Color::rgb(255, 0, 0));
    let root = Node::element(1, "p", rtl_block(), vec![Node::text(2, &format!("{LAM}{ALEF}")),
        Node::element(3, "span", red, vec![Node::text(4, FATHA)])]);
    let runs = by_node(&layout(&root, &mut Shaper::default()));
    assert_eq!((runs[&2].1.as_deref(), runs[&2].2), (Some("\u{0644}\u{0627}"), 7.0), "the pair: {runs:?}");
    assert!(runs[&4].0 == FATHA && runs[&4].1.as_deref() != Some(""), "the red mark inks itself: {runs:?}");

    // `ل<span>́</span>ا`: an inherited combining acute of another script in its own node is a
    // unit of the pair's group: the lam and the mark ink nothing, the alef draws all three over
    // the group's one query (ligature 7 and this measurer's 6 for the acute).
    let mut shaper = Shaper::default();
    let root = Node::element(1, "p", rtl_block(), vec![Node::text(2, LAM),
        Node::element(3, "span", style(Display::Inline), vec![Node::text(4, ACUTE)]), Node::text(5, ALEF)]);
    let tree = layout(&root, &mut shaper);
    let runs = by_node(&tree);
    assert_eq!((runs[&2].1.as_deref(), runs[&4].1.as_deref(), runs[&5].1.as_deref()),
        (Some(""), Some(""), Some("\u{0644}\u{0301}\u{0627}")), "inherited acute: {runs:?}");
    assert_eq!(runs[&2].2 + runs[&4].2 + runs[&5].2, 13.0, "the group's boxes share its advance: {runs:?}");
    assert_eq!(layout(&root, &mut Replay(shaper.cache)), tree, "relayout from the cache");
}

#[test]
fn only_the_pair_forms_a_split_ligatures_group() {
    // Right to left `ل<span>اب</span>`: beh (isolated after the right-joining alef) stays out of
    // the group the alef draws over both halves of the pair.
    let root = Node::element(1, "p", rtl_block(), vec![Node::text(2, LAM),
        Node::element(3, "span", style(Display::Inline), vec![Node::text(4, &format!("{ALEF}{BEH}"))])]);
    assert_eq!(lines(&layout(&root, &mut Shaper::default())),
        [[r(BEH, None, 10.0), r(ALEF, Some("\u{0644}\u{0627}"), 3.5), r(LAM, Some(""), 3.5)]]);
}

#[test]
fn a_pair_split_between_equal_sibling_spans_fits_as_one_glyph() {
    // `<span>ل</span><span>ا</span>` under `overflow-wrap: anywhere` fits its 7px ligature in 7px.
    let mut s = block(7.0);
    Arc::make_mut(&mut s.inherited).overflow_wrap = OverflowWrap::Anywhere;
    let root = Node::element(1, "p", s, vec![Node::element(2, "span", style(Display::Inline), vec![Node::text(3, LAM)]),
        Node::element(4, "span", style(Display::Inline), vec![Node::text(5, ALEF)])]);
    let got = lines(&layout(&root, &mut Shaper::default()));
    assert_eq!(got.len(), 1, "one line: {got:?}");
    assert_eq!(got[0].iter().map(|r| r.2).sum::<f32>(), 7.0, "the pair's single advance: {got:?}");
}

#[test]
fn a_break_taken_inside_a_joined_pair_gives_back_each_letters_own_advance() {
    // A ranked overflow break between two nowrap spans of a `break-word` block, 6px wide: the
    // pair (7) overflows, the break is taken, and the initial lam (4) and final alef (8) each
    // keep their joins on their own lines.
    let mut s = block(6.0);
    Arc::make_mut(&mut s.inherited).overflow_wrap = OverflowWrap::BreakWord;
    let nowrap = || span(&|s| Arc::make_mut(&mut s.inherited).white_space = WhiteSpace::NoWrap);
    let root = Node::element(1, "p", s, vec![Node::element(2, "span", nowrap(), vec![Node::text(3, LAM)]),
        Node::element(4, "span", nowrap(), vec![Node::text(5, ALEF)])]);
    assert_eq!(lines(&layout(&root, &mut Shaper::default())),
        [[r(LAM, Some("\u{0644}\u{200D}"), 4.0)], [r(ALEF, Some("\u{200D}\u{0627}"), 8.0)]], "overflow break");

    // A discretionary hyphen between the lam and the alef, 6px wide: the same two advances,
    // the hyphen after the lam.
    let root = Node::element(1, "p", block(6.0), vec![Node::text(2, &format!("{LAM}\u{00AD}{ALEF}"))]);
    let got = lines(&layout(&root, &mut Shaper::default()));
    let arabic = |line: &Vec<Run>| line.iter().filter(|r| r.0.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c))).cloned().collect::<Vec<_>>();
    assert_eq!(got.iter().map(arabic).collect::<Vec<_>>(), [[r(LAM, Some("\u{0644}\u{200D}"), 4.0)], [r(ALEF, Some("\u{200D}\u{0627}"), 8.0)]],
        "hyphen break: {got:?}");
}

#[test]
fn a_single_edge_ellipsis_records_the_repeated_letter_it_kept() {
    // Right to left in 14px, `<span>بب</span>ب` (initial 4 + medial 5, final 8) overflows at the
    // left. The ellipsis keeps one protected beh of the span, 10px alone, which moves the cut
    // edge left of where it was: the kept letter is the logical first, joined forward.
    let root = Node::element(1, "p", clipped(rtl_block(), 14.0), vec![
        Node::element(2, "span", style(Display::Inline), vec![Node::text(3, &BEH.repeat(2))]), Node::text(4, BEH)]);
    let got = lines(&layout(&root, &mut Shaper::default()));
    let kept: Vec<Run> = got[0].iter().filter(|r| r.0.contains(BEH)).cloned().collect();
    assert_eq!(kept, [r(BEH, Some("\u{0628}\u{200D}"), 10.0)], "{got:?}");
}

#[test]
fn custom_markers_keep_their_bidi_order_and_their_joins_in_a_column() {
    // `Aمكتبة` right to left shows the Arabic left of the `A`; paint gets the Arabic in logical
    // order where it shows, then the `A`.
    let mut s = clipped(rtl_block(), 40.0);
    s.box_style.ext.get_or_insert_with(Default::default).text_overflow_str = Some(format!("A{LIBRARY}"));
    let got = lines(&layout(&Node::element(1, "p", s, vec![Node::text(2, "abcdefghijklmnop")]), &mut Shaper::default()));
    let marker = got[0].iter().find(|r| r.0.contains('A')).cloned();
    let visual: String = LIBRARY.chars().rev().chain(['A']).collect();
    assert_eq!(marker.map(|r| (r.0, r.1)), Some((visual, Some(format!("{LIBRARY}A")))), "{got:?}");

    // An Arabic marker down a sideways column: one cell per letter, each with its joins.
    let mut s = clipped(vertical("sideways-rl", "mixed", 60.0, 24.0, false), 24.0);
    s.box_style.height = LengthOrAuto::px(60.0);
    s.box_style.ext.get_or_insert_with(Default::default).text_overflow_str = Some(LIBRARY.into());
    let tree = layout(&Node::element(1, "div", s, vec![Node::text(2, "abcdefghijklmnop")]), &mut Shaper::default());
    let cells: Vec<(String, Option<String>)> = tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items).filter_map(|i| match i {
        LineItem::Text(t) if t.text.chars().all(|c| ('\u{0600}'..='\u{06FF}').contains(&c)) => Some((t.text.clone(), t.shaping_text.as_deref().map(str::to_owned))),
        _ => None,
    }).collect();
    let z = "\u{200D}";
    let expect: Vec<(String, Option<String>)> = [("\u{0629}", format!("{z}\u{0629}")), ("\u{0628}", format!("{z}\u{0628}{z}")),
        ("\u{062A}", format!("{z}\u{062A}{z}")), ("\u{0643}", format!("{z}\u{0643}{z}")), ("\u{0645}", format!("\u{0645}{z}"))]
        .into_iter().map(|(t, s)| (t.to_owned(), Some(s))).collect();
    assert_eq!(cells, expect, "sideways marker cells");
}

#[test]
fn a_content_sized_float_reserves_its_physical_height_down_a_vertical_multicol() {
    // A 10px-wide float whose height comes from a 40px child.
    let mut float = style(Display::Block);
    float.box_style.float = Float::Left;
    float.box_style.width = LengthOrAuto::px(10.0);
    let mut tall = style(Display::Block);
    tall.box_style.height = LengthOrAuto::px(40.0);
    let content = vec![Node::element(2, "i", float, vec![Node::element(4, "b", tall, vec![])]), Node::text(3, "ab")];
    let cols = layout(&Node::element(1, "div", vertical("vertical-rl", "mixed", 120.0, 12.0, true), content), &mut Shaper::default());
    let (f, root) = (cols.nodes[cols.index_of(LayoutNodeId(2)).unwrap()].border_box, cols.nodes[0].content_box);
    assert_eq!((root.right() - f.right(), f.y - root.y, f.width, f.height), (0.0, 0.0, 10.0, 40.0), "{f:?} in {root:?}");
    let cells: Vec<(String, f32)> = cols.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items).filter_map(|i| match i {
        LineItem::Text(t) => Some((t.text.clone(), t.rect.y - root.y)),
        _ => None,
    }).collect();
    assert_eq!(cells, [("a".to_owned(), 40.0), ("b".to_owned(), 46.0)], "the text starts below the float's 40px");
}
