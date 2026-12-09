//! CSS Text 3 §7.3 justification opportunities for a finished line: word
//! separators for `text-justify: auto | inter-word`, the boundaries next to
//! ideographs for `auto`, and every typographic character unit (cursive scripts
//! excepted) for `inter-character`.
#![forbid(unsafe_code)]

use crate::bfc::Ctx;
use crate::ifc::{Lines, Piece, PieceKind};
use crate::ifc_wrap::box_lca;
use crate::inline_segs::SPLIT_TAB;

impl<'a, 's> Lines<'a, 's> {
    fn justify_method(&self, piece: &Piece) -> Option<&str> {
        let style = if piece.owner == 0 { &self.b.style } else {
            &self.inner.children[self.boxes[piece.owner].child].style
        };
        crate::text_hang::property(style, makepad_web_css::PropId::TextJustify)
    }

    /// Inter-character expansion needs separately positionable glyph clusters.
    /// Wait until the line has wrapped so it introduces no soft wrap opportunities.
    pub(crate) fn justification(&self, ctx: &mut Ctx, pieces: &mut Vec<Piece>) -> Vec<usize> {
        use crate::line_break::{grapheme_indices, is_cjk, is_word_separator};
        let split = |p: &Piece| matches!(p.kind, PieceKind::Text { space: false, start, end, .. }
            if self.justify_method(p) == Some("inter-character") && end > start
            && crate::line_break::next_grapheme_end(&self.segs.buf[start..end], 0) < end - start);
        if pieces.iter().any(split) {
            let original = std::mem::take(pieces);
            pieces.reserve(original.len());
            for p in original {
                if split(&p) {
                    let PieceKind::Text { start, end, .. } = p.kind else { unreachable!() };
                    let text = &self.segs.buf[start..end];
                    let mut from = start;
                    for (i, unit) in grapheme_indices(text) {
                        let after = start + i + unit.len();
                        if unit.chars().next().is_some_and(crate::text_transform::is_cursive)
                            && self.segs.buf[after..end].chars().next().is_some_and(crate::text_transform::is_cursive) {
                            continue;
                        }
                        let mut cluster = self.text_piece(&p, from, after, ctx);
                        from = after;
                        if after != end { cluster.hyphen_end = 0; }
                        pieces.push(cluster);
                    }
                } else { pieces.push(p); }
            }
        }
        let mut counts = vec![0; pieces.len()];
        let after_tab = pieces.iter().rposition(|p| p.split == SPLIT_TAB).map_or(0, |i| i + 1);
        let mut previous = None;
        for (i, p) in pieces.iter().enumerate().skip(after_tab) {
            if p.dropped || p.hung { continue; }
            let method = self.justify_method(p);
            let inter_char = method == Some("inter-character");
            let (separator, ideograph, atomic) = match p.kind {
                PieceKind::Text { start, end, .. } if start < end => {
                    let text = &self.segs.buf[start..end];
                    let separator = text.chars().all(is_word_separator);
                    if method != Some("none") && !inter_char && separator { counts[i] = text.chars().count(); }
                    (separator, text.chars().next().is_some_and(is_cjk), false)
                }
                PieceKind::Atomic { .. } => (false, false, true),
                _ => continue,
            };
            if let Some((j, prior_method, was_separator, was_ideograph, was_atomic)) = previous {
                let previous_piece: &Piece = &pieces[j];
                let boundary = if previous_piece.owner == p.owner { method } else {
                    let owner = box_lca(&self.boxes, p.owner, previous_piece.owner);
                    self.justify_method(&Piece { owner, ..*p })
                };
                let both_inter_char = boundary == Some("inter-character");
                let auto = matches!(method, None | Some("auto")) && matches!(prior_method, None | Some("auto"));
                if (both_inter_char && !(atomic && was_atomic))
                    || (auto && (ideograph || was_ideograph) && !(separator || was_separator))
                { counts[j] = 1; }
            }
            previous = Some((i, method, separator, ideograph, atomic));
        }
        counts
    }
}
