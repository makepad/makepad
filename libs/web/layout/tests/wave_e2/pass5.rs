#![forbid(unsafe_code)]
//! Wave E2, pass 5: ligature ownership across owners and marks, wrap and override advances,
//! `text-overflow` survivors and markers, percentage edges, vertical clusters and floats, and
//! the linear cost of repeated lam-alef pairs.

use super::*;
use makepad_web_css::{BoxShadow, Float};

const LAM: &str = "\u{0644}";
const ALEF: &str = "\u{0627}";
const BEH: &str = "\u{0628}";
const FATHA: &str = "\u{064E}";

fn rtl_block() -> ComputedStyle {
    let mut s = block(400.0);
    Arc::make_mut(&mut s.inherited).direction = Direction::Rtl;
    s
}

fn red() -> ComputedStyle {
    let mut s = style(Display::Inline);
    Arc::make_mut(&mut s.inherited).color = Color::rgb(255, 0, 0);
    s
}

#[test]
fn a_lam_in_a_differently_painted_span_never_takes_the_alefs_ligature() {
    // `<span style="color:red">ل</span>ا`: the colours differ, so two glyphs keep their joins.
    let root = Node::element(1, "p", rtl_block(), vec![Node::element(2, "span", red(), vec![Node::text(3, LAM)]), Node::text(4, ALEF)]);
    assert_eq!(lines(&layout(&root, &mut Shaper::default())),
        [[r(ALEF, Some("\u{200D}\u{0627}"), 8.0), r(LAM, Some("\u{0644}\u{200D}"), 4.0)]], "red lam");

    // Effects and backdrops around the lam also keep two glyphs.
    let two = [r(ALEF, Some("\u{200D}\u{0627}"), 8.0), r(LAM, Some("\u{0644}\u{200D}"), 4.0)];
    let span = |f: &dyn Fn(&mut ComputedStyle)| { let mut s = style(Display::Inline); f(&mut s); s };
    let cases = [
        ("filter: url(#f)", span(&|s| s.box_style.ext.get_or_insert_with(Default::default).filter_css = Some("url(#f)".into()))),
        ("background-color", span(&|s| s.box_style.paint_mut().background_color = Color::rgb(0, 0, 255))),
        ("box-shadow", span(&|s| s.box_style.paint_mut().box_shadow = vec![BoxShadow { offset_x: 1.0, offset_y: 1.0, blur: 0.0, spread: 0.0,
            color: Color::rgb(0, 0, 0), inset: false }])),
    ];
    for (name, s) in cases {
        let root = Node::element(1, "p", rtl_block(), vec![Node::element(2, "span", s, vec![Node::text(3, LAM)]), Node::text(4, ALEF)]);
        assert_eq!(lines(&layout(&root, &mut Shaper::default())), [two.clone()], "{name}");
    }
}

#[test]
fn a_mark_in_a_third_node_joins_the_pair_group_unless_it_paints_differently() {
    // `ل<span>َ</span>ا`: one query measures lam, mark and alef together; the alef's run draws
    // all three, the mark's and the lam's runs ink nothing.
    let content = |span: ComputedStyle| vec![Node::text(2, LAM), Node::element(3, "span", span, vec![Node::text(4, FATHA)]), Node::text(5, ALEF)];
    let mut shaper = Shaper::default();
    let root = Node::element(1, "p", rtl_block(), content(style(Display::Inline)));
    let tree = layout(&root, &mut shaper);
    assert!(shaper.queries.iter().any(|q| q == "\u{0644}\u{064E}\u{0627}"), "one group query: {:?}", shaper.queries);
    let runs = by_node(&tree);
    assert_eq!((runs[&2].1.as_deref(), runs[&4].1.as_deref(), runs[&5].1.as_deref()),
        (Some(""), Some(""), Some("\u{0644}\u{064E}\u{0627}")), "inherited mark: {runs:?}");
    assert_eq!(runs[&2].2 + runs[&4].2 + runs[&5].2, 7.0, "the group's hit boxes share its advance: {runs:?}");
    assert_eq!(layout(&root, &mut Replay(shaper.cache)), tree, "relayout from the cache");

    // A red mark breaks the ligature; the lam and the alef still join through it.
    let runs = by_node(&layout(&Node::element(1, "p", rtl_block(), content(red())), &mut Shaper::default()));
    assert_eq!((runs[&2].clone(), runs[&5].clone()), (r(LAM, Some("\u{0644}\u{200D}"), 4.0), r(ALEF, Some("\u{200D}\u{0627}"), 8.0)),
        "red mark: {runs:?}");
    assert!(runs[&4].0 == FATHA && runs[&4].1.as_deref() != Some(""), "the red mark draws itself: {runs:?}");
}

#[test]
fn a_fitting_ligature_stays_on_the_line_and_an_override_keeps_the_pairs_width() {
    // `بلاب` under `anywhere` at 7px: initial beh 4 + final lam-alef 3 fill the first line.
    let mut s = block(7.0);
    Arc::make_mut(&mut s.inherited).overflow_wrap = OverflowWrap::Anywhere;
    let tree = layout(&Node::element(1, "p", s, vec![Node::text(2, "\u{0628}\u{0644}\u{0627}\u{0628}")]), &mut Shaper::default());
    assert_eq!(lines(&tree), [vec![r("\u{0627}\u{0644}\u{0628}", Some("\u{0628}\u{0644}\u{0627}"), 7.0)], vec![r(BEH, None, 10.0)]]);

    // A left-to-right override of same-node `علا`: ain 4, then the lam draws the 3px pair over
    // both halves; together exactly the whole word's 7.
    let mut bdo = style(Display::Inline);
    extra(&mut bdo, PropId::UnicodeBidi, "bidi-override");
    let tree = layout(&Node::element(1, "p", block(400.0), vec![Node::element(2, "bdo", bdo, vec![Node::text(3, "\u{0639}\u{0644}\u{0627}")])]),
        &mut Shaper::default());
    assert_eq!(lines(&tree), [[r("\u{0639}", Some("\u{0639}\u{200D}"), 4.0), r(LAM, Some("\u{200D}\u{0644}\u{0627}"), 1.5),
        r(ALEF, Some(""), 1.5)]], "even-level override");
}

fn ellipsized(rtl: bool, width: f32, text: &str, f: &dyn Fn(&mut ComputedStyle)) -> Vec<Vec<Run>> {
    let mut s = if rtl { rtl_block() } else { block(width) };
    s.box_style.width = LengthOrAuto::px(width);
    Arc::make_mut(&mut s.inherited).white_space = WhiteSpace::NoWrap;
    s.box_style.overflow_x = Overflow::Hidden;
    s.box_style.misc_mut().text_overflow = TextOverflow::Ellipsis;
    f(&mut s);
    lines(&layout(&Node::element(1, "p", s, vec![Node::text(2, text)]), &mut Shaper::default()))
}

fn arabic(line: &[Run]) -> Vec<Run> {
    line.iter().filter(|r| r.0.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c))).cloned().collect()
}

#[test]
fn text_overflow_survivors_keep_their_cut_side_and_custom_markers_keep_logical_text() {
    // `ببب` (17px) in 16px keeps a run of behs that is both a prefix and a suffix of the word:
    // its logical end in a left-to-right paragraph (the visual start), its logical start in a
    // right-to-left one. Each keeps the join toward the cut.
    for rtl in [false, true] {
        let got = ellipsized(rtl, 16.0, &BEH.repeat(3), &|_| {});
        let run = arabic(&got[0]);
        assert!(run.len() == 1 && !run[0].0.is_empty() && run[0].0.len() < BEH.len() * 3, "rtl {rtl}: a cut inside the word: {got:?}");
        let kept = if rtl { format!("{}{ZWJ}", run[0].0) } else { format!("{ZWJ}{}", run[0].0) };
        assert_eq!(run[0].1.as_deref(), Some(kept.as_str()), "rtl {rtl}: {got:?}");
    }

    // A custom Arabic marker shows its visual order and paints its logical text.
    for rtl in [false, true] {
        let got = ellipsized(rtl, 40.0, "abcdefghijklmnop", &|s| {
            s.box_style.ext.get_or_insert_with(Default::default).text_overflow_str = Some(LIBRARY.into());
        });
        let marker = arabic(&got[0]);
        let visual: String = LIBRARY.chars().rev().collect();
        assert_eq!(marker.iter().map(|r| (r.0.clone(), r.1.clone())).collect::<Vec<_>>(), [(visual, Some(LIBRARY.to_owned()))],
            "rtl {rtl}: {got:?}");
    }
}

#[test]
fn an_edge_percentage_hidden_by_clamping_still_replans_at_its_basis() {
    // `padding-left: calc(10% - 15px)` is 0 at bases 0 and 100, and 5px at 200.
    for (width, joined) in [(0.0, true), (100.0, true), (200.0, false)] {
        let mut span = style(Display::Inline);
        span.box_style.padding.left = LengthPercentage::Calc(Arc::new(CalcNode::Value { px: -15.0, percent: 10.0 }));
        let ain = "\u{0639}";
        let root = Node::element(1, "p", block(width), vec![Node::text(2, ain), Node::element(3, "span", span, vec![Node::text(4, ain)]), Node::text(5, ain)]);
        let runs = by_node(&layout(&root, &mut Shaper::default()));
        assert_eq!(runs[&4].1.as_deref().is_some_and(|s| s.starts_with(ZWJ)), joined, "at {width}px: {runs:?}");
    }
}

#[test]
fn columns_project_whole_graphemes_and_upright_arabic_stands_unjoined() {
    let flag = "\u{1F1EF}\u{1F1F5}";
    let hangul = "\u{1100}\u{1161}\u{11A8}";
    for mode in ["vertical-rl", "sideways-rl"] {
        let tree = layout(&Node::element(1, "div", vertical(mode, "mixed", 100.0, 24.0, false),
            vec![Node::text(2, &format!("a{flag}b{hangul}"))]), &mut FixedTextMeasurer);
        let texts: Vec<String> = units(&tree).into_iter().flatten().map(|u| u.0).collect();
        assert_eq!(texts, ["a", flag, "b", hangul], "{mode}: one cell per grapheme");
    }
    // Upright `لا` neither joins nor ligates: two isolated 10px letters down the column.
    let tree = layout(&Node::element(1, "div", vertical("vertical-rl", "upright", 100.0, 24.0, false), vec![Node::text(2, "\u{0644}\u{0627}")]),
        &mut Shaper::default());
    let mut cells: Vec<(String, f32)> = units(&tree).into_iter().flatten().map(|u| (u.0, u.2[3])).collect();
    cells.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(cells, [(ALEF.to_owned(), 10.0), (LAM.to_owned(), 10.0)], "upright cells");
    assert!(tree.nodes[0].lines.iter().flat_map(|l| &l.items).all(|i| !matches!(i, LineItem::Text(t) if t.shaping_text.is_some())), "no joins");
    // A measurer that charges for ZWJ gets plain cluster queries: 6 + 6, its horizontal 12.
    let tree = layout(&Node::element(1, "div", vertical("sideways-rl", "mixed", 100.0, 24.0, false), vec![Node::text(2, "\u{0644}\u{0627}")]),
        &mut FixedTextMeasurer);
    assert_eq!(units(&tree).into_iter().flatten().map(|u| u.2[3]).collect::<Vec<_>>(), [6.0, 6.0], "fixed measurer cells");
}

#[test]
fn a_non_square_float_beside_text_projects_once_in_a_vertical_multicol() {
    let mut float = style(Display::Block);
    float.box_style.float = Float::Left;
    (float.box_style.width, float.box_style.height) = (LengthOrAuto::px(10.0), LengthOrAuto::px(40.0));
    let content = || vec![Node::element(2, "i", float.clone(), vec![]), Node::text(3, "ab")];
    let cols = layout(&Node::element(1, "div", vertical("vertical-rl", "mixed", 120.0, 12.0, true), content()), &mut Shaper::default());
    // The float sits at the line-left (top) edge of the first column, against its block-start
    // (right) side, upright at its own size.
    let (f, root) = (cols.nodes[cols.index_of(LayoutNodeId(2)).unwrap()].border_box, cols.nodes[0].content_box);
    assert_eq!((root.right() - f.right(), f.y - root.y, f.width, f.height), (0.0, 0.0, 10.0, 40.0), "{f:?} in {root:?}");
    // The text follows it down the same column: one 6px cell per letter from 40px.
    let cells: Vec<(String, f32, f32)> = cols.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items).filter_map(|i| match i {
        LineItem::Text(t) => Some((t.text.clone(), t.rect.y - root.y, t.rect.height)),
        _ => None,
    }).collect();
    assert_eq!(cells, [("a".to_owned(), 40.0, 6.0), ("b".to_owned(), 46.0, 6.0)]);
}

#[test]
fn repeated_lam_alef_pairs_cost_linear_work_in_columns_and_wraps() {
    let cost = |pairs: usize| {
        let word = "\u{0644}\u{0627}".repeat(pairs);
        let mut work = (0, 0);
        let mut narrow = block(9.0);
        Arc::make_mut(&mut narrow.inherited).overflow_wrap = OverflowWrap::Anywhere;
        for s in [vertical("sideways-rl", "mixed", 60.0, 2000.0, false), narrow] {
            let mut shaper = Shaper::default();
            layout(&Node::element(1, "p", s, vec![Node::text(2, &word)]), &mut shaper);
            work.0 += shaper.queries.len();
            work.1 += shaper.queries.iter().map(String::len).sum::<usize>();
        }
        work
    };
    let ((q1, b1), (q2, b2)) = (cost(100), cost(200));
    assert!(q2 * 10 <= q1 * 21 && b2 * 10 <= b1 * 21, "twice the pairs cost about twice the work: {q1} → {q2} queries, {b1} → {b2} bytes");
}
