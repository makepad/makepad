//! `text-wrap: balance` (CSS Text 4): the lines of a short block are
//! evened out by wrapping at the narrowest width that keeps their count.
//!
//! Cost: `STEPS` more inline layouts of a block that asks for it, plus one
//! at the width found; a block that does not ask pays one comparison.

use crate::box_tree::{BoxNode, InlineItem};
use crate::floats::FloatContext;
use makepad_web_css::TextWrap;

/// A longer block wraps as usual, which CSS Text 4 allows a UA to do.
const MAX_LINES: usize = 10;
/// Halvings of the width: the result is within a thousandth of it.
const STEPS: usize = 10;

/// Whether a block laid out into `lines` lines is balanced: it asks for
/// it, has two to `MAX_LINES` lines, and no float shortens or joins them.
pub(crate) fn applies(b: &BoxNode<'_>, floats: &FloatContext, lines: usize) -> bool {
    b.style.inherited.text_wrap == TextWrap::Balance
        && (2..=MAX_LINES).contains(&lines)
        && floats.shelves.is_empty()
        && !b.inline.iter().any(|i| matches!(i, InlineItem::Float(_)))
}

/// The smallest width up to `full` (to within `full / 2^STEPS`) at which
/// `keeps` still holds. `keeps` must hold at `full` and be monotonic: a
/// wider wrap width never adds a line.
pub(crate) fn narrowest(full: f32, mut keeps: impl FnMut(f32) -> bool) -> f32 {
    let (mut lo, mut hi) = (0.0, full);
    for _ in 0..STEPS {
        let mid = (lo + hi) / 2.0;
        if keeps(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LineItem};
    use makepad_web_css::{ComputedStyle, Display, Hyphens, TextAlign, TextWrap};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    /// The lines of `text` in a block `width` wide, as `(x, text)`; glyphs
    /// are 6px wide.
    fn lines(width: f32, text: &str, set: impl Fn(&mut makepad_web_css::InheritedStyle)) -> Vec<(f32, String)> {
        let mut style = ComputedStyle::default();
        style.box_style.display = Display::Block;
        let inh = Arc::make_mut(&mut style.inherited);
        inh.font_size = 10.0;
        set(inh);
        let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, text)]);
        let tree = compute_layout(&root, Size::new(width, 100.0), &mut FixedTextMeasurer);
        let text_of = |l: &crate::LineBox| l.items.iter().find_map(|i| match i {
            LineItem::Text(t) => Some((t.rect.x, t.text.clone())),
            _ => None,
        });
        tree.nodes[0].lines.iter().filter_map(text_of).collect()
    }

    #[test]
    fn balance_evens_lines_and_soft_hyphens_break_only_where_the_hyphen_fits() {
        let own = |v: &[(f32, &str)]| v.iter().map(|(x, t)| (*x, t.to_string())).collect::<Vec<_>>();
        // 60px holds ten glyphs: greedy wrapping leaves a lone word.
        assert_eq!(lines(60.0, "aa bb cc dd", |_| {}), own(&[(0.0, "aa bb cc"), (0.0, "dd")]), "greedy");
        assert_eq!(lines(60.0, "aa bb cc dd", |i| i.text_wrap = TextWrap::Balance), own(&[(0.0, "aa bb"), (0.0, "cc dd")]), "balanced");
        let right = |i: &mut makepad_web_css::InheritedStyle| (i.text_wrap, i.text_align) = (TextWrap::Balance, TextAlign::Right);
        assert_eq!(lines(60.0, "aa bb cc dd", right), own(&[(30.0, "aa bb"), (30.0, "cc dd")]), "balanced lines align in the full width");
        assert_eq!(lines(60.0, "aa bb", |i| i.text_wrap = TextWrap::Balance), own(&[(0.0, "aa bb")]), "one line is left alone");
        assert_eq!(lines(30.0, "aa bb cc", |i| i.text_wrap = TextWrap::NoWrap), own(&[(0.0, "aa bb cc")]), "nowrap");
        // 30px holds five glyphs.
        assert_eq!(lines(60.0, "aaaa\u{AD}bbbb", |_| {}), own(&[(0.0, "aaaabbbb")]), "an unused soft hyphen is not shown");
        assert_eq!(lines(30.0, "aaaa\u{AD}bbbb", |_| {}), own(&[(0.0, "aaaa\u{2010}"), (0.0, "bbbb")]), "a break shows the hyphen");
        assert_eq!(lines(30.0, "a aaa\u{AD}bb", |_| {}), own(&[(0.0, "a"), (0.0, "aaabb")]), "no break where the hyphen does not fit");
        assert_eq!(lines(30.0, "aaaaa\u{AD}bbb", |_| {}), own(&[(0.0, "aaaaa\u{2010}"), (0.0, "bbb")]), "an empty line breaks at the first one");
        assert_eq!(lines(30.0, "aaaa\u{AD}bbbb", |i| i.hyphens = Hyphens::None), own(&[(0.0, "aaaabbbb")]), "hyphens: none");
    }
}
