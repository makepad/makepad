//! CSS Text 3 §8.2 letter-spacing boundary adjustments for inline formatting:
//! the nearest-common-ancestor rule across inline boxes, atomic inlines, and
//! text-empty inline boxes, plus the line-end trim.
#![forbid(unsafe_code)]

use crate::bfc::EPS;
use crate::ifc::{InlineBox, Lines, Piece, PieceKind};
use crate::inline_segs::{Segs, SPLIT_TAB};
use crate::text_transform::{ends_with_spacing_cluster, trailing_letter_spacing};

fn box_depth(boxes: &[InlineBox], mut idx: usize) -> usize {
    let mut d = 0;
    while idx > 0 {
        idx = boxes[idx].parent;
        d += 1;
    }
    d
}

pub(crate) fn box_lca(boxes: &[InlineBox], mut a: usize, mut b: usize) -> usize {
    let (mut da, mut db) = (box_depth(boxes, a), box_depth(boxes, b));
    while da > db {
        a = boxes[a].parent;
        da -= 1;
    }
    while db > da {
        b = boxes[b].parent;
        db -= 1;
    }
    while a != b {
        a = boxes[a].parent;
        b = boxes[b].parent;
    }
    a
}

/// Finds the last `Close` index of any contiguous run of text-empty inline boxes
/// (`Open(k) ... Close(k)` containing no visible text or atomic inlines) immediately
/// following `after_idx` and strictly before `before_idx`.
fn last_empty_inline_close(pieces: &[Piece], after_idx: usize, before_idx: usize) -> Option<usize> {
    let mut i = after_idx + 1;
    let mut last_close = None;
    while i < before_idx {
        match pieces[i].kind {
            PieceKind::Open(id) => {
                let mut j = i + 1;
                let mut empty = false;
                while j < before_idx {
                    match pieces[j].kind {
                        PieceKind::Close(cid) if cid == id => {
                            empty = true;
                            break;
                        }
                        PieceKind::Open(_) | PieceKind::Close(_) => j += 1,
                        _ => break,
                    }
                }
                if empty {
                    last_close = Some(j);
                    i = j + 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    last_close
}

/// CSS Text 3 §8.2:
/// - Letter-spacing between two characters (or a character and an atomic inline) in
///   different inline boxes uses their nearest common ancestor's `letter-spacing`.
/// - No letter-spacing is applied between consecutive atomic inlines.
/// - Letter-spacing is applied after any intervening text-empty inline boxes.
/// - No letter-spacing is applied at the end of a line (trimmed directly on the last
///   visible text piece).
///
/// Returns `(piece_adj, after_close_ls)`.
pub(crate) fn boundary_ls_adjustments(
    boxes: &[InlineBox],
    segs: &Segs,
    pieces: &[Piece],
) -> (Vec<f32>, Vec<f32>, bool) {
    let mut adj = vec![0.0f32; pieces.len()];
    let mut after_close = vec![0.0f32; pieces.len()];
    let mut prev_vis: Option<(usize, bool)> = None; // (piece_idx, is_atomic)
    let close_to_lca = |start_owner: usize, lca: usize, pi: usize, idx: usize| -> Option<usize> {
        let mut cur = start_owner;
        let mut last = None;
        for (k, pk) in pieces.iter().enumerate().take(idx).skip(pi + 1) {
            if let PieceKind::Close(cid) = pk.kind {
                if cid == cur && cid != lca {
                    last = Some(k);
                    cur = boxes[cur].parent;
                }
            }
        }
        last
    };
    for (idx, p) in pieces.iter().enumerate() {
        if p.dropped || p.hung {
            continue;
        }
        match p.kind {
            PieceKind::Text { start, end, .. } if start < end => {
                if let Some((pi, prev_atomic)) = prev_vis {
                    let lca = box_lca(boxes, pieces[pi].owner, p.owner);
                    let lca_ls = segs.fonts[boxes[lca].font].font.letter_spacing;
                    if prev_atomic {
                        if lca_ls.abs() > EPS {
                            let ck = close_to_lca(pieces[pi].owner, lca, pi, idx);
                            let after = last_empty_inline_close(pieces, ck.unwrap_or(pi), idx).or(ck);
                            if let Some(lc) = after {
                                after_close[lc] += lca_ls;
                            } else {
                                adj[pi] += lca_ls;
                            }
                        }
                    } else if let PieceKind::Text { start: ps, end: pe, font: pf, .. } = pieces[pi].kind {
                        if pieces[pi].split != SPLIT_TAB && ends_with_spacing_cluster(&segs.buf[ps..pe]) {
                            let lca_ls = crate::text_transform::boundary_tracking(lca_ls, &segs.buf[ps..pe], &segs.buf[start..end]);
                            let own_ls = segs.fonts[pf].font.letter_spacing;
                            let ck = close_to_lca(pieces[pi].owner, lca, pi, idx);
                            let after = last_empty_inline_close(pieces, ck.unwrap_or(pi), idx).or(ck);
                            if let Some(lc) = after {
                                if own_ls.abs() > EPS {
                                    adj[pi] -= own_ls;
                                }
                                if lca_ls.abs() > EPS {
                                    after_close[lc] += lca_ls;
                                }
                            } else if pieces[pi].owner != p.owner && (lca_ls - own_ls).abs() > EPS {
                                adj[pi] += lca_ls - own_ls;
                            }
                        }
                    }
                }
                prev_vis = Some((idx, false));
            }
            PieceKind::Atomic { .. } => {
                if let Some((pi, prev_atomic)) = prev_vis {
                    if !prev_atomic {
                        if let PieceKind::Text { start: ps, end: pe, font: pf, .. } = pieces[pi].kind {
                            if pieces[pi].split != SPLIT_TAB && ends_with_spacing_cluster(&segs.buf[ps..pe]) {
                                let lca = box_lca(boxes, pieces[pi].owner, p.owner);
                                let lca_ls = segs.fonts[boxes[lca].font].font.letter_spacing;
                                let own_ls = segs.fonts[pf].font.letter_spacing;
                                let ck = close_to_lca(pieces[pi].owner, lca, pi, idx);
                                let after = last_empty_inline_close(pieces, ck.unwrap_or(pi), idx).or(ck);
                                if let Some(lc) = after {
                                    if own_ls.abs() > EPS {
                                        adj[pi] -= own_ls;
                                    }
                                    if lca_ls.abs() > EPS {
                                        after_close[lc] += lca_ls;
                                    }
                                } else if (lca_ls - own_ls).abs() > EPS {
                                    adj[pi] += lca_ls - own_ls;
                                }
                            }
                        }
                    }
                }
                prev_vis = Some((idx, true));
            }
            _ => {}
        }
    }
    let mut trimmed_end_ls = false;
    if let Some((i, false)) = prev_vis {
        if let PieceKind::Text { start, end, font, .. } = pieces[i].kind {
            if pieces[i].split != SPLIT_TAB {
                let ls = trailing_letter_spacing(&segs.fonts[font].font, &segs.buf[start..end]);
                adj[i] -= ls;
                trimmed_end_ls = ls != 0.0;
            }
        }
    }
    (adj, after_close, trimmed_end_ls)
}

/// Net width delta (CSS Text 3 §8.2) applied at the boundary between two consecutive
/// visible pieces `prev` and `next` on a line.
pub(crate) fn pair_ls_adj(boxes: &[InlineBox], segs: &Segs, prev: &Piece, next: &Piece) -> f32 {
    match (prev.kind, next.kind) {
        (PieceKind::Atomic { .. }, PieceKind::Text { start, end, .. }) if start < end => {
            let lca = box_lca(boxes, prev.owner, next.owner);
            segs.fonts[boxes[lca].font].font.letter_spacing
        }
        (PieceKind::Text { start: ps, end: pe, font: pf, .. }, PieceKind::Text { start, end, .. })
            if ps < pe
                && start < end
                && prev.owner != next.owner
                && prev.split != SPLIT_TAB
                && ends_with_spacing_cluster(&segs.buf[ps..pe]) =>
        {
            let lca = box_lca(boxes, prev.owner, next.owner);
            let lca_ls = segs.fonts[boxes[lca].font].font.letter_spacing;
            let own_ls = segs.fonts[pf].font.letter_spacing;
            crate::text_transform::boundary_tracking(lca_ls, &segs.buf[ps..pe], &segs.buf[start..end]) - own_ls
        }
        (PieceKind::Text { start: ps, end: pe, font: pf, .. }, PieceKind::Atomic { .. })
            if ps < pe && prev.split != SPLIT_TAB && ends_with_spacing_cluster(&segs.buf[ps..pe]) =>
        {
            let lca = box_lca(boxes, prev.owner, next.owner);
            let lca_ls = segs.fonts[boxes[lca].font].font.letter_spacing;
            let own_ls = segs.fonts[pf].font.letter_spacing;
            lca_ls - own_ls
        }
        _ => 0.0,
    }
}

impl<'a, 's> Lines<'a, 's> {
    /// Sum of CSS Text 3 §8.2 boundary letter-spacing adjustments across `self.pieces`
    /// followed by the non-trailing visible pieces of `extra`.
    pub(super) fn ls_adj_with(&self, extra: &[Piece]) -> f32 {
        let leading_gap = if self.has_content { 0.0 } else {
            extra.iter().find(|p| matches!(p.kind, PieceKind::Text { start, end, .. } if end > start)
                || matches!(p.kind, PieceKind::Atomic { .. })).map_or(0.0, |p| p.autospace_before)
        };
        if !self.segs.fonts.iter().any(|f| f.font.letter_spacing.abs() > EPS) {
            return -leading_gap;
        }
        let mut vis_end = extra.len();
        while vis_end > 0 {
            let p = &extra[vis_end - 1];
            match p.kind {
                PieceKind::Open(_) | PieceKind::Close(_) | PieceKind::OutOfFlow(_) => vis_end -= 1,
                PieceKind::Text { space: true, collapsible, hang_uncond, hang_cond, .. }
                    if !p.after_zwsp && (collapsible || hang_uncond || hang_cond) =>
                {
                    vis_end -= 1;
                }
                _ => break,
            }
        }
        let mut prev: Option<&Piece> = None;
        let mut sum = -leading_gap;
        for p in self.pieces.iter().chain(extra[..vis_end].iter()) {
            if p.dropped || p.hung {
                continue;
            }
            let visible = match p.kind {
                PieceKind::Text { start, end, .. } => start < end,
                PieceKind::Atomic { .. } => true,
                _ => false,
            };
            if !visible {
                continue;
            }
            if let Some(prev_p) = prev {
                sum += pair_ls_adj(&self.boxes, self.segs, prev_p, p);
            }
            prev = Some(p);
        }
        sum
    }
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LineItem};
    use makepad_web_css::{BoxStyle, ComputedStyle, Display, WhiteSpace};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    fn spaced(display: Display, ls: f32, children: Vec<LayoutInputNode>) -> LayoutInputNode {
        let mut s = ComputedStyle { box_style: BoxStyle { display, ..Default::default() }, ..Default::default() };
        let inh = Arc::make_mut(&mut s.inherited);
        (inh.font_size, inh.letter_spacing, inh.white_space) = (10.0, ls, WhiteSpace::Pre);
        LayoutInputNode::element(if display == Display::Block { 1 } else { 10 }, "x", s, children)
    }

    /// Each text run of the root's single line: its text, x and width.
    fn runs(root: LayoutInputNode) -> Vec<(String, f32, f32)> {
        let tree = compute_layout(&root, Size::new(400.0, 400.0), &mut FixedTextMeasurer);
        tree.nodes[0].lines[0].items.iter().filter_map(|i| match i {
            LineItem::Text(t) => Some((t.text.clone(), t.rect.x, t.rect.width)),
            _ => None,
        }).collect()
    }

    #[test]
    fn letter_spacing_suppressed_at_inline_box_and_grapheme_edges() {
        let text = LayoutInputNode::text;
        // 6px advances. The root spaces letters by 4px, the span not at all: the boundary
        // spacing on each side of the span is the common ancestor's (the root's) 4px, and
        // the line's last letter gets none.
        let r = runs(spaced(Display::Block, 4.0, vec![text(2, "a"), spaced(Display::Inline, 0.0, vec![text(11, "b")]), text(3, "c")]));
        assert_eq!(r, [("a".into(), 0.0, 10.0), ("b".into(), 10.0, 6.0), ("c".into(), 20.0, 6.0)],
            "a | span b | c: 4px after a and after the span, none after the last letter");
        // The reverse: a spaced span inside an unspaced root loses its spacing at both box edges.
        let r = runs(spaced(Display::Block, 0.0, vec![text(2, "a"), spaced(Display::Inline, 4.0, vec![text(11, "bb")]), text(3, "c")]));
        assert_eq!(r, [("a".into(), 0.0, 6.0), ("bb".into(), 6.0, 16.0), ("c".into(), 22.0, 6.0)],
            "spacing only between the span's own letters");
        // No spacing inside a grapheme cluster: e + U+0301 is one unit.
        let r = runs(spaced(Display::Block, 4.0, vec![text(2, "e\u{301}x")]));
        assert_eq!(r[0].2, 3.0 * 6.0 + 4.0, "one 4px gap between the two clusters, none inside one or at the end");
    }
}
