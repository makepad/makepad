#![forbid(unsafe_code)]
//! Find in page: the boxes of a text's occurrences in the laid-out page, case-insensitively.
//! Cost: one pass over the page's text fragments, measuring only the ones that match.

use crate::PageSession;
use makepad_web_types as wt;

/// The boxes of every occurrence of `query` in the page's text; none for an empty query.
pub(crate) fn find_rects(s: &PageSession, m: &mut dyn wt::TextMeasurer, query: &str) -> Vec<wt::Rect> {
    let fold = |c: char| c.to_lowercase().next().unwrap_or(c);
    let query: Vec<char> = query.chars().map(fold).collect();
    let mut out = Vec::new();
    if query.is_empty() { return out; }
    let tree = s.paint_tree();
    for item in tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items) {
        let makepad_web_layout::LineItem::Text(frag) = item else { continue };
        let folded: Vec<char> = frag.text.chars().map(fold).collect();
        let mut matches = folded.windows(query.len()).enumerate().filter(|(_, window)| *window == query);
        let Some(first) = matches.next() else { continue };
        let font = tree.fragment_font(frag);
        let full = m.measure_width(font, &frag.text);
        let scale = if full > 0. && frag.rect.width > 0. { frag.rect.width / full } else { 1. };
        let mut offsets: Vec<usize> = frag.text.char_indices().map(|(i, _)| i).collect();
        offsets.push(frag.text.len());
        let mut next = 0;
        for (start, _) in std::iter::once(first).chain(matches) {
            if start < next { continue; }
            next = start + query.len();
            let x = m.measure_width(font, &frag.text[..offsets[start]]) * scale;
            let w = m.measure_width(font, &frag.text[offsets[start]..offsets[next]]) * scale;
            out.push(wt::Rect::new(frag.rect.x + x, frag.rect.y, w, frag.rect.height));
        }
    }
    out
}
