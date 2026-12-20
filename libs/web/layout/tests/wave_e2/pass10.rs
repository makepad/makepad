#![forbid(unsafe_code)]
//! Wave E2, pass 10: two breakable lam-alefs that share a piece, an upright custom marker, and
//! max-content sizing of a breakable lam-alef.

use super::*;

const LAM: &str = "\u{0644}";
const ALEF: &str = "\u{0627}";
const SHY: &str = "\u{00AD}";

#[test]
fn two_breakable_lam_alefs_sharing_a_piece_both_fit_as_ligatures() {
    // `ل&shy;ال&shy;ا`: the middle piece ends the first pair and starts the second. Both draw
    // 7px ligatures, so the word fits a 14px line unbroken, each pair over its own 7px: the
    // middle piece halves between its alef side and its lam side.
    let text = format!("{LAM}{SHY}{ALEF}{LAM}{SHY}{ALEF}");
    for size in [10.0, 100.0] {
        let k = size / 10.0;
        let mut p = block(14.0 * k);
        let inh = Arc::make_mut(&mut p.inherited);
        (inh.direction, inh.font_size) = (Direction::Rtl, size);
        let tree = layout(&Node::element(1, "p", p, vec![Node::text(2, &text)]), &mut Shaper::default());
        let got = lines(&tree);
        assert_eq!(got.len(), 1, "{size}px: unbroken: {got:?}");
        assert!(!got[0].iter().any(|r| r.0.contains(['-', '\u{2010}'])), "{size}px: no hyphen: {got:?}");
        let mut pairs: Vec<(String, f32, f32)> = tree.nodes[0].lines[0].items.iter().filter_map(|i| match i {
            LineItem::Text(t) if !t.text.is_empty() => Some((t.text.replace(SHY, ""), t.rect.x, t.rect.width)),
            _ => None,
        }).collect();
        pairs.sort_by(|a, b| a.1.total_cmp(&b.1));
        let (pair, w) = (format!("{ALEF}{LAM}"), 7.0 * k);
        assert_eq!(pairs, [(pair.clone(), 0.0, w), (pair, w, w)],
            "{size}px: right to left, the first pair from x = {w} and the second from x = 0, each {w} wide (not 7.5 and 6.5)");
    }
}

#[test]
fn an_upright_custom_marker_reserves_one_cell_per_cluster() {
    // Upright in a column, `text-overflow: "لا"` draws two unjoined 10px cells, not one 7px
    // ligature: the line keeps 40px of its 60px for six 6px letters.
    let mut s = vertical("vertical-rl", "upright", 60.0, 24.0, false);
    Arc::make_mut(&mut s.inherited).white_space = WhiteSpace::NoWrap;
    (s.box_style.overflow_x, s.box_style.overflow_y) = (Overflow::Hidden, Overflow::Hidden);
    s.box_style.misc_mut().text_overflow = TextOverflow::Ellipsis;
    s.box_style.ext.get_or_insert_with(Default::default).text_overflow_str = Some(format!("{LAM}{ALEF}"));
    let tree = layout(&Node::element(1, "div", s, vec![Node::text(2, "abcdefghijklmnop")]), &mut Shaper::default());
    let cells: Vec<(String, f32)> = tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items).filter_map(|i| match i {
        LineItem::Text(t) if !t.text.is_empty() => Some((t.text.clone(), t.rect.height)),
        _ => None,
    }).collect();
    let marker: Vec<f32> = cells.iter().filter(|c| !c.0.is_ascii()).map(|c| c.1).collect();
    assert_eq!(marker, [10.0, 10.0], "two upright cells at their own height: {cells:?}");
    let text: f32 = cells.iter().filter(|c| c.0.is_ascii()).map(|c| c.1).sum();
    assert_eq!(text, 36.0, "six letters fit above the marker: {cells:?}");
}

#[test]
fn max_content_holds_a_breakable_lam_alef_as_one_ligature() {
    // `x ل&shy;اب`: unbroken, the pair draws one 7px ligature before a 10px beh (17px); broken at
    // the soft hyphen, the lam (4) and the alef (8) keep their own forms.
    let text = format!("x {LAM}{SHY}{ALEF}\u{0628}");
    let sized = |width: LengthOrAuto| {
        let mut s = style(Display::Block);
        s.box_style.width = width;
        layout(&Node::element(1, "p", s, vec![Node::text(2, &text)]), &mut Shaper::default())
    };
    let max = sized(LengthOrAuto::MaxContent);
    let got = lines(&max);
    assert_eq!(got.len(), 1, "one line: {got:?}");
    assert_eq!(got[0].iter().map(|r| r.2).sum::<f32>(), 29.0, "x, a space and 17px: {got:?}");
    assert_eq!(max.nodes[0].content_box.width, 29.0, "max-content reserves the unbroken line: {got:?}");
    assert_eq!(sized(LengthOrAuto::MinContent).nodes[0].content_box.width, 18.0, "min-content: the alef and beh after the break");
}
