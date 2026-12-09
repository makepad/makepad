//! CSS Text Phase II whitespace processing. Preserved spaces retain their
//! glyph advances even when some or all of that width hangs outside the line.

use crate::ifc::{LineEnd, Piece, PieceKind};

/// Return the alignment width and the physically left/right hanging advances.
/// The caller reserves indentation and the final letter-spacing separately.
pub(crate) fn resolve_line_hang(pieces: &mut [Piece], avail_width: f32, line_end: LineEnd,
    rtl: bool) -> (f32, f32, f32) {
    let mut width: f32 = pieces.iter().map(|p| p.width + p.autospace_before).sum();
    let mut hung = 0.0;
    let mut trim = true;
    let mut hang_sequence = false;
    let mut unconditional = false;
    for p in pieces.iter_mut().rev() {
        let PieceKind::Text { space: true, collapsible, hang_uncond, hang_cond, .. } = p.kind else {
            if matches!(p.kind, PieceKind::Open(_) | PieceKind::Close(_) | PieceKind::OutOfFlow(_)) {
                continue;
            }
            break;
        };
        if trim && (collapsible || p.drop_at_line_end) {
            width -= p.width;
            p.dropped = true;
            continue;
        }
        trim = false;
        let amount = if hang_cond && line_end != LineEnd::Wrap && !unconditional {
            (width - avail_width).max(0.0).min(p.width)
        } else if hang_uncond || hang_cond || (hang_sequence && collapsible) {
            p.width
        } else {
            break;
        };
        width -= amount;
        hung += amount;
        p.hung = amount > 0.0;
        if amount < p.width { break; }
        hang_sequence = true;
        unconditional |= hang_uncond;
    }
    if rtl { (width, hung, 0.0) } else { (width, 0.0, hung) }
}

use crate::inline_segs::{Segs, SPLIT_TAB};
use crate::text_transform::trailing_letter_spacing;

/// Trailing `letter-spacing` at the end of a non-trailing text sequence in `pieces`.
pub(crate) fn trailing_ls_of(segs: &Segs, pieces: &[Piece], post_hang: bool) -> f32 {
    for p in pieces.iter().rev() {
        if p.dropped || p.hung {
            continue;
        }
        match p.kind {
            PieceKind::Open(_) | PieceKind::Close(_) | PieceKind::OutOfFlow(_) => {}
            PieceKind::Text { space: true, collapsible, hang_uncond, hang_cond, .. }
                if !post_hang && !p.after_zwsp && (collapsible || hang_uncond || hang_cond) => {}
            PieceKind::Text { start, end, font, .. } if p.split != SPLIT_TAB && start < end => {
                return trailing_letter_spacing(&segs.fonts[font].font, &segs.buf[start..end]);
            }
            _ => return 0.0,
        }
    }
    0.0
}
