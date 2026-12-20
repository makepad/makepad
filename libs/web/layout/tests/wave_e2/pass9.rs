#![forbid(unsafe_code)]
//! Wave E2, pass 9: a custom marker reserves the width it draws at.

use super::*;

#[test]
fn a_cursive_custom_marker_reserves_the_width_it_draws_at() {
    // `text-overflow: "لا"` on a 60px right-to-left line of 6px Latin letters: the marker shows
    // as `ال` and draws one 7px lam-alef glyph, so 53px stay for the text: eight letters, not the
    // six a 20px reservation of two separate letters would leave.
    let mut s = block(60.0);
    Arc::make_mut(&mut s.inherited).direction = Direction::Rtl;
    Arc::make_mut(&mut s.inherited).white_space = WhiteSpace::NoWrap;
    (s.box_style.overflow_x, s.box_style.overflow_y) = (Overflow::Hidden, Overflow::Hidden);
    s.box_style.misc_mut().text_overflow = TextOverflow::Ellipsis;
    s.box_style.ext.get_or_insert_with(Default::default).text_overflow_str = Some("\u{0644}\u{0627}".into());
    let mut shaper = Shaper::default();
    let root = Node::element(1, "p", s, vec![Node::text(2, "abcdefghijklmnop")]);
    let tree = layout(&root, &mut shaper);
    let got = lines(&tree);
    assert_eq!(got.len(), 1, "{got:?}");
    let marker = got[0].iter().find(|r| r.0.contains('\u{0644}')).cloned();
    assert_eq!(marker, Some(r("\u{0627}\u{0644}", Some("\u{0644}\u{0627}"), 7.0)), "the marker's fragment takes its glyph's width: {got:?}");
    let text: f32 = got[0].iter().filter(|r| r.0.is_ascii()).map(|r| r.2).sum();
    assert_eq!(text, 48.0, "eight letters fit beside the marker: {got:?}");
    assert_eq!(layout(&root, &mut Replay(shaper.cache)), tree, "relayout from the cache");
}
