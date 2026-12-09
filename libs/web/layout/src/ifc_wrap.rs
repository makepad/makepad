#![forbid(unsafe_code)]
//! Line-wrapping helpers for [`crate::ifc::Lines`]: chunk accumulation,
//! soft-hyphen breaking, `overflow-wrap` / `word-break: break-word` splitting,
//! and tab-stop recomputation. CSS Text 3 §8.2 letter-spacing boundary
//! adjustments live in the `ls` submodule (`ifc_ls.rs`).

use crate::bfc::{Ctx, EPS};
use crate::box_tree::BoxNode;
use crate::floats::place_inline_float;
use crate::ifc::{LineEnd, Lines, Piece, PieceKind};
use crate::inline_segs::{
    tab_advance, wraps, SPLIT_NONE, SPLIT_OVERFLOW, SPLIT_OVERFLOW_MIN, SPLIT_TAB,
};
use crate::line_break::next_grapheme_end;
use crate::paintable::FragItem;
use crate::text_transform::trailing_letter_spacing;
use makepad_web_types::Rect;

#[path = "ifc_hang.rs"]
mod hang;
pub(crate) use hang::{resolve_line_hang, trailing_ls_of};
#[path = "ifc_ls.rs"]
mod ls;
pub(crate) use ls::{boundary_ls_adjustments, box_lca};

pub(crate) fn union_opt(a: Option<Rect>, b: Rect) -> Rect {
    let Some(a) = a else {
        return b;
    };
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

/// A lam-alef the chunk joined across two pieces: their indices, and the width each gave up
/// for half the pair's single query.
#[derive(Clone, Copy)]
pub(crate) struct SplitPair {
    lam: usize,
    alef: usize,
    lam_gave: f32,
    alef_gave: f32,
}

#[derive(Default)]
pub(crate) struct Chunk<'a> {
    pub(crate) pieces: Vec<Piece>,
    pub(crate) width: f32,
    /// Width of a trailing space that can hang outside the line.
    pub(crate) trailing: f32,
    /// Soft hyphens inside the chunk: the pieces before each, and their width.
    pub(crate) soft: Vec<(usize, f32)>,
    /// Overflow-only breaks (LCA `overflow-wrap` between `nowrap` spans, breaks inside
    /// `wrap-inside: avoid` boxes): the pieces before each, their width and their rank.
    pub(crate) ov_breaks: Vec<(usize, f32, u8)>,
    /// Floats encountered mid-chunk (before a non-breaking continuation) and deferred
    /// until the chunk is committed to its final line (CSS 2.1 §9.5.1 Rule 6).
    pub(crate) floats: Vec<(&'a BoxNode<'a>, usize)>,
}

impl<'a> Chunk<'a> {
    pub(crate) fn has_inline_content(&self) -> bool {
        self.pieces.iter().any(|p| match p.kind {
            PieceKind::Text { start, end, .. } => start < end,
            PieceKind::Atomic { .. } => true,
            PieceKind::Open(_) | PieceKind::Close(_) | PieceKind::OutOfFlow(_) => false,
        })
    }

    pub(crate) fn push(&mut self, p: Piece) {
        self.width += p.width + p.autospace_before;
        match p.kind {
            PieceKind::Text { space: true, collapsible, hang_uncond, hang_cond, .. }
                if !p.after_zwsp && (collapsible || hang_uncond || hang_cond) =>
            {
                self.trailing += p.width;
            }
            PieceKind::Close(_) | PieceKind::OutOfFlow(_) => {}
            _ => self.trailing = 0.0,
        }
        self.pieces.push(p);
        if p.hyphen_end > 0 {
            self.soft.push((self.pieces.len(), self.width));
        }
        if p.ov_break_depth > 0 {
            self.ov_breaks.push((self.pieces.len(), self.width, p.ov_break_depth));
        }
    }
}

impl<'a, 's> Lines<'a, 's> {
    pub(crate) fn sync_band(&mut self, need: f32) {
        let font = &self.segs.fonts[self.boxes[0].font];
        (self.left, self.avail) = self.floats.fit(self.origin, &mut self.y, font.above + font.below, self.full_width, need);
    }

    pub(crate) fn room(&self) -> f32 {
        let wrap = self.para_wraps.get(self.para_idx).copied().unwrap_or(self.wrap);
        if wrap < self.full_width {
            (self.avail - (self.full_width - wrap)).max(0.0)
        } else {
            self.avail
        }
    }

    pub(crate) fn push_piece(&mut self, mut p: Piece) {
        if !self.has_content { p.autospace_before = 0.0; }
        match p.kind {
            PieceKind::Text { start, end, space: true, collapsible: true, .. } => {
                if start == end || !self.has_content {
                    // A removed segment break or collapsible space at the start of a line goes away.
                    return;
                }
            }
            PieceKind::Text { start, end, .. } => {
                if start < end {
                    self.has_content = true;
                }
            }
            PieceKind::Atomic { .. } => self.has_content = true,
            PieceKind::Open(_) | PieceKind::Close(_) | PieceKind::OutOfFlow(_) => {}
        }
        self.width += p.width + p.autospace_before;
        self.pieces.push(p);
    }

    pub(crate) fn text_piece(&self, like: &Piece, start: usize, end: usize, ctx: &mut Ctx) -> Piece {
        let mut p = *like;
        if let PieceKind::Text { item, font, space, collapsible, hang_uncond, hang_cond, start: original_start, .. } = like.kind {
            if start != original_start { p.autospace_before = 0.0; }
            p.kind = PieceKind::Text { item, start, end, font, space, collapsible, hang_uncond, hang_cond };
            // In its joining context: a cut keeps both sides' contextual forms.
            p.width = crate::inline_segs::measure_range(ctx.measurer, &self.segs.fonts[font].font, self.segs, start..end, &self.segs.joining);
        }
        p
    }

    /// [`join_split_pair`] for text pieces `lam` and `alef`.
    fn split_pair(&self, ctx: &mut Ctx, lam: &Piece, alef: &Piece) -> Option<(f32, f32)> {
        let (PieceKind::Text { start, end: cut, font, .. }, PieceKind::Text { start: at, end, font: next_font, .. }) =
            (lam.kind, alef.kind) else { return None };
        join_split_pair(ctx.measurer, self.segs, (start, cut, font, lam.width), (at, end, next_font, alef.width))
    }

    /// The next text piece of `pieces` from `from`, across inline box edges, empty text and
    /// zero-width out-of-flow placeholders; `None` at an atomic inline or a placeholder with width.
    fn next_text(pieces: &[Piece], from: usize) -> Option<usize> {
        for (i, p) in pieces.iter().enumerate().skip(from) {
            match p.kind {
                PieceKind::Text { start, end, .. } if start < end => return Some(i),
                PieceKind::Text { .. } | PieceKind::Open(_) | PieceKind::Close(_) => {}
                PieceKind::OutOfFlow(_) if p.width == 0.0 => {}
                PieceKind::OutOfFlow(_) | PieceKind::Atomic { .. } => return None,
            }
        }
        None
    }

    /// Gives both pieces of each split lam-alef in `pieces` half of the pair's query, and moves
    /// the widths of the soft-hyphen and overflow breaks after each pair along by the changes
    /// before them. Returns the change in the pieces' total width, and per pair its lam and alef
    /// pieces and what each gave up (see [`Self::unjoin_at`]). Cost: one pass over the pieces,
    /// and a binary search per break.
    fn join_split_pairs(&self, ctx: &mut Ctx, pieces: &mut [Piece], soft: &mut [(usize, f32)], ov: &mut [(usize, f32, u8)]) -> (f32, Vec<SplitPair>) {
        // Per joined pair: its alef's piece, and the total change up to and including it.
        let mut shifts: Vec<(usize, f32)> = Vec::new();
        let mut pairs = Vec::new();
        let mut total = 0.0;
        // Each text piece tries the next one; a barrier between them ends only that try.
        let mut lam = 0;
        while lam < pieces.len() {
            let next = matches!(pieces[lam].kind, PieceKind::Text { .. }).then(|| Self::next_text(pieces, lam + 1)).flatten();
            let Some((alef, (lam_w, alef_w))) = next.and_then(|a| self.split_pair(ctx, &pieces[lam], &pieces[a]).map(|w| (a, w))) else {
                lam += 1;
                continue;
            };
            total += lam_w + alef_w - pieces[lam].width - pieces[alef].width;
            pairs.push(SplitPair { lam, alef, lam_gave: pieces[lam].width - lam_w, alef_gave: pieces[alef].width - alef_w });
            (pieces[lam].width, pieces[alef].width) = (lam_w, alef_w);
            shifts.push((alef, total));
            // The alef's piece may hold the lam of the next pair (`ل&shy;ال&shy;ا`): it tries next.
            lam = alef;
        }
        if !shifts.is_empty() {
            let before = |piece: usize| shifts[..shifts.partition_point(|s| s.0 < piece)].last().map_or(0.0, |s| s.1);
            soft.iter_mut().for_each(|b| b.1 += before(b.0));
            ov.iter_mut().for_each(|b| b.1 += before(b.0));
        }
        (total, pairs)
    }

    /// Before the chunk breaks at piece `n`: a joined pair the break separates draws no ligature,
    /// so its lam and alef take back their own contextual widths. The rest of the chunk
    /// (`needed`, once the line's prefix is taken off) and the later breaks grow by that change;
    /// a break's own prefix width already holds its lam's own width. Then drops the pairs before
    /// the break and counts the others' pieces from `shift`, where the rest starts.
    fn unjoin_at(pieces: &mut [Piece], pairs: &mut Vec<SplitPair>, n: usize, shift: usize, soft: &mut [(usize, f32)],
        ov: &mut [(usize, f32, u8)], needed: &mut f32) {
        for p in pairs.iter().filter(|p| p.lam < n && n <= p.alef) {
            pieces[p.lam].width += p.lam_gave;
            pieces[p.alef].width += p.alef_gave;
            let change = p.lam_gave + p.alef_gave;
            *needed += change;
            soft.iter_mut().filter(|b| b.0 > p.alef).for_each(|b| b.1 += change);
            ov.iter_mut().filter(|b| b.0 > p.alef).for_each(|b| b.1 += change);
        }
        pairs.retain(|p| p.lam >= shift);
        pairs.iter_mut().for_each(|p| (p.lam, p.alef) = (p.lam - shift, p.alef - shift));
    }

    pub(crate) fn inline_stacking_parent(&self, mut owner: usize) -> Option<u32> {
        while owner > 0 {
            let f = &self.inner.children[self.boxes[owner].child];
            if makepad_web_css::forms_stacking_context(&f.style, true, false) {
                return Some(f.order);
            }
            owner = self.boxes[owner].parent;
        }
        None
    }

    pub(crate) fn close_fragment(
        &mut self,
        top: (usize, usize, f32),
        opened_here: bool,
        closed_here: bool,
        pen: f32,
        baseline: f32,
        eff_shift: f32,
        items: &mut [FragItem],
    ) {
        let ib_ltr = self.boxes[top.0].ltr;
        let (keep_left, keep_right) = if ib_ltr {
            (opened_here, closed_here)
        } else {
            (closed_here, opened_here)
        };
        self.close_fragment_edges(top, keep_left, keep_right, pen, baseline, eff_shift, items);
    }

    pub(crate) fn close_fragment_edges(
        &mut self,
        top: (usize, usize, f32),
        keep_left: bool,
        keep_right: bool,
        pen: f32,
        baseline: f32,
        eff_shift: f32,
        items: &mut [FragItem],
    ) {
        let (index, slot, x0) = top;
        let segs = self.segs;
        let ib = &mut self.boxes[index];
        let f = &segs.fonts[ib.font];
        let rect = Rect::new(
            x0,
            baseline + eff_shift - f.ascent - ib.top,
            pen - x0,
            f.ascent + f.descent + ib.top + ib.bottom,
        );
        let orig_child = ib.child;
        if self.ellipsize_overflow {
            self.closed.push((index, slot));
        } else {
            ib.rect = Some(union_opt(ib.rect, rect));
        }
        let mut paint_child = orig_child;
        if !(keep_left && keep_right) {
            let orig = &self.inner.children[orig_child];
            let bs = &orig.style.box_style;
            let zero_lp = makepad_web_css::LengthPercentage::ZERO;
            let text_clip = bs
                .ext
                .as_deref()
                .and_then(|e| e.bg_clips_css.as_ref())
                .is_some_and(|v| v.contains(&"text"));
            let has_left = bs.border_width.left > 0.0
                || bs.padding.left != zero_lp
                || bs.border_radius[0] != zero_lp
                || bs.border_radius[3] != zero_lp;
            let has_right = bs.border_width.right > 0.0
                || bs.padding.right != zero_lp
                || bs.border_radius[1] != zero_lp
                || bs.border_radius[2] != zero_lp;
            if !text_clip
                && ((!keep_left && has_left) || (!keep_right && has_right))
            {
                let mut s = (*orig.style).clone();
                let mut border = orig.border;
                let mut padding = orig.padding;
                if !keep_left {
                    s.box_style.border_width.left = 0.0;
                    s.box_style.border_style[3] = makepad_web_types::BorderStyle::None;
                    s.box_style.padding.left = zero_lp.clone();
                    s.box_style.border_radius[0] = zero_lp.clone();
                    s.box_style.border_radius[3] = zero_lp.clone();
                    border.left = 0.0;
                    padding.left = 0.0;
                }
                if !keep_right {
                    s.box_style.border_width.right = 0.0;
                    s.box_style.border_style[1] = makepad_web_types::BorderStyle::None;
                    s.box_style.padding.right = zero_lp.clone();
                    s.box_style.border_radius[1] = zero_lp.clone();
                    s.box_style.border_radius[2] = zero_lp;
                    border.right = 0.0;
                    padding.right = 0.0;
                }
                let mut frag = crate::paintable::Frag::bare(orig.id, orig.order, std::sync::Arc::new(s));
                frag.content = crate::paintable::PaintContent::Inline;
                frag.pos = makepad_web_types::Point::new(rect.x, rect.y);
                frag.size = makepad_web_types::Size::new(rect.width, rect.height);
                frag.border = border;
                frag.padding = padding;
                frag.inline_parent = orig.inline_parent;
                paint_child = self.inner.children.len();
                self.inner.children.push(frag);
            }
        }
        items[slot] = FragItem::InlineBox { child: paint_child, rect };
    }

    pub(crate) fn tab_origin(&self) -> f32 {
        if self.ltr { self.left } else { self.full_width - self.left - self.avail }
    }

    pub(crate) fn recompute_tabs(&self, ctx: &mut Ctx, pieces: &mut [Piece]) -> f32 {
        let mut x = self.tab_origin() + self.width;
        let mut total = 0.0;
        let mut trailing = 0.0;
        let half_ch = ctx.measurer.measure_width(&self.segs.fonts[self.boxes[0].font].font, "0") / 2.0;
        for p in pieces.iter_mut() {
            if p.split == SPLIT_TAB && p.tab_stop > 0.0 {
                p.width = tab_advance(x, p.tab_stop, half_ch);
            }
            x += p.width + p.autospace_before;
            total += p.width + p.autospace_before;
            match p.kind {
                PieceKind::Text { space: true, collapsible, hang_uncond, hang_cond, .. }
                    if !p.after_zwsp && (collapsible || hang_uncond || hang_cond) =>
                {
                    trailing += p.width;
                }
                PieceKind::Close(_) => {}
                _ => trailing = 0.0,
            }
        }
        total - trailing
    }

    /// Places pieces one by one, cutting splittable words where the line ends.
    pub(crate) fn place_split(&mut self, ctx: &mut Ctx, pieces: Vec<Piece>) {
        let allow_break_before_space = pieces
            .iter()
            .any(|p| matches!(p.split, SPLIT_OVERFLOW | SPLIT_OVERFLOW_MIN));
        let mut can_break_before = false;
        let mut idx = 0usize;
        while idx < pieces.len() {
            let p = pieces[idx];
            idx += 1;
            let (mut start, end, font) = match p.kind {
                PieceKind::Text { start, end, font, space: false, .. }
                    if p.split != SPLIT_NONE && p.split != SPLIT_TAB && start < end =>
                {
                    (start, end, font)
                }
                PieceKind::Text { space: true, collapsible: false, hang_uncond: false, hang_cond: false, .. }
                    if allow_break_before_space
                        && self.has_content
                        && self.width + self.ls_adj_with(std::slice::from_ref(&p)) + p.width > self.room() + EPS =>
                {
                    self.finish_line(ctx, LineEnd::Wrap);
                    self.push_piece(p);
                    can_break_before = false;
                    continue;
                }
                PieceKind::Close(_) | PieceKind::OutOfFlow(_) => {
                    self.push_piece(p);
                    continue;
                }
                _ => {
                    if can_break_before && self.has_content {
                        // CSS Text 3 §5.5: an `overflow-wrap: break-word|anywhere` inline span
                        // also allows breaking immediately after its final character when the
                        // following non-splittable run would overflow the line.
                        let mut run_end = idx;
                        while run_end < pieces.len() {
                            match pieces[run_end].kind {
                                PieceKind::Text { space: false, start, end, .. }
                                    if pieces[run_end].split != SPLIT_NONE
                                        && pieces[run_end].split != SPLIT_TAB
                                        && start < end =>
                                {
                                    break;
                                }
                                _ => run_end += 1,
                            }
                        }
                        let run = &pieces[idx - 1..run_end];
                        let run_w: f32 = run.iter().map(|q| q.width).sum();
                        let run_ls = trailing_ls_of(self.segs, run, false);
                        let run_adj = self.ls_adj_with(run);
                        if self.width + run_adj + run_w - run_ls > self.room() + EPS {
                            self.finish_line(ctx, LineEnd::Wrap);
                        }
                    }
                    self.push_piece(p);
                    can_break_before = false;
                    continue;
                }
            };
            loop {
                let mut rest = self.text_piece(&p, start, end, ctx);
                let ls_adj = self.ls_adj_with(std::slice::from_ref(&rest));
                let room = self.room() - self.width - ls_adj;
                let rest_ls = trailing_letter_spacing(&self.segs.fonts[font].font, &self.segs.buf[start..end]);
                // A lam whose alef follows first tries the intact pair: one ligature, half each.
                let ahead = Self::next_text(&pieces, idx).and_then(|a| self.split_pair(ctx, &rest, &pieces[a]).map(|w| (a, w)));
                let pair_end = |a: usize| match pieces[a].kind { PieceKind::Text { end, .. } => end, _ => end };
                if let Some((a, (lam_w, alef_w))) = ahead.filter(|&(a, (lam_w, alef_w))| {
                    lam_w + alef_w - trailing_letter_spacing(&self.segs.fonts[font].font, &self.segs.buf[start..pair_end(a)]) <= room + EPS
                }) {
                    rest.width = lam_w;
                    self.push_piece(rest);
                    for q in &pieces[idx..a] {
                        self.push_piece(*q);
                    }
                    let mut alef = pieces[a];
                    alef.width = alef_w;
                    self.push_piece(alef);
                    idx = a + 1;
                    break;
                }
                // The alef of a split lam-alef placed before adds what the pair's ligature leaves of the lam.
                let last = (0..self.pieces.len()).rev().take_while(|&i| matches!(self.pieces[i].kind, PieceKind::Text { .. } | PieceKind::Open(_) | PieceKind::Close(_))
                        || (matches!(self.pieces[i].kind, PieceKind::OutOfFlow(_)) && self.pieces[i].width == 0.0))
                    .find(|&i| matches!(self.pieces[i].kind, PieceKind::Text { .. }));
                let pair = last.and_then(|i| self.split_pair(ctx, &self.pieces[i], &rest).map(|w| (w, i)));
                if pair.map_or(rest.width, |((lam_w, alef_w), i)| lam_w + alef_w - self.pieces[i].width) - rest_ls <= room + EPS {
                    if let Some(((lam_w, alef_w), i)) = pair {
                        self.width += lam_w - self.pieces[i].width;
                        (self.pieces[i].width, rest.width) = (lam_w, alef_w);
                    }
                    self.push_piece(rest);
                    break;
                }
                let segs = self.segs;
                let text = &segs.buf[start..end];
                let font_spec = &segs.fonts[font].font;
                let mut clusters = Vec::new();
                let mut pos = 0;
                while pos < text.len() {
                    let next = next_grapheme_end(text, pos);
                    clusters.push((pos, next));
                    pos = next;
                }
                let mut cut = 0;
                for &(_, c1) in &clusters {
                    let w = crate::inline_segs::measure_range(ctx.measurer, font_spec, segs, start..start + c1, &segs.joining);
                    let ls = trailing_letter_spacing(font_spec, &text[..c1]);
                    if w - ls > room + EPS {
                        // A prefix that parts a lam from its alef may not fit where the one
                        // ligature of the longer prefix does.
                        if c1 < text.len() && crate::inline_segs::join_at(text, c1).1 {
                            continue;
                        }
                        break;
                    }
                    cut = c1;
                }
                if cut == 0 {
                    if self.has_content {
                        self.finish_line(ctx, LineEnd::Wrap);
                        continue;
                    }
                    // An empty line takes at least one extended grapheme cluster.
                    cut = clusters.first().map_or(text.len(), |&(_, c1)| c1);
                }
                if cut >= text.len() {
                    self.push_piece(rest);
                    break;
                }
                self.inner.balance_splits += 1;
                let head = self.text_piece(&p, start, start + cut, ctx);
                self.push_piece(head);
                self.finish_line(ctx, LineEnd::Wrap);
                start += cut;
            }
            can_break_before = true;
        }
    }

    pub(crate) fn place_inline_float_now(&mut self, ctx: &mut Ctx, child: &'a BoxNode<'a>, owner: usize) {
        let font = &self.segs.fonts[self.boxes[0].font];
        let mut line_h = font.above + font.below;
        for p in &self.pieces {
            if let PieceKind::Atomic { height, .. } = p.kind {
                line_h = line_h.max(height);
            }
        }
        // Trailing collapsible spaces collapse at a line break and do not push a float down.
        let mut trail_ws = 0.0f32;
        for p in self.pieces.iter().rev() {
            match p.kind {
                PieceKind::Text { space: true, collapsible: true, .. } => trail_ws += p.width,
                PieceKind::Open(_) | PieceKind::Close(_) | PieceKind::OutOfFlow(_) => {}
                _ => break,
            }
        }
        let line_w = if self.has_content { (self.width - trail_ws).max(0.0) } else { 0.0 };
        let mut f = place_inline_float(
            ctx, child, self.floats, self.origin, self.full_width, self.definite_h, self.y, line_w, line_h,
        );
        f.inline_parent = (owner > 0).then(|| self.boxes[owner].child);
        self.inner.children.push(f);
        self.sync_band(0.0);
    }

    /// Puts a chunk on the current line, or on the next when it does not fit.
    pub(crate) fn commit(&mut self, ctx: &mut Ctx, chunk: &mut Chunk<'a>) {
        self.commit_at_end(ctx, chunk, LineEnd::Wrap);
    }

    pub(crate) fn commit_at_end(&mut self, ctx: &mut Ctx, chunk: &mut Chunk<'a>, end: LineEnd) {
        if chunk.pieces.is_empty() && chunk.floats.is_empty() {
            return;
        }
        let mut pieces = std::mem::take(&mut chunk.pieces);
        let mut soft = std::mem::take(&mut chunk.soft);
        let mut ov_breaks = std::mem::take(&mut chunk.ov_breaks);
        let deferred_floats = std::mem::take(&mut chunk.floats);
        let (joined, pairs) = self.join_split_pairs(ctx, &mut pieces, &mut soft, &mut ov_breaks);
        let needed = chunk.width - chunk.trailing + joined;
        (chunk.width, chunk.trailing) = (0.0, 0.0);
        if !pieces.is_empty() {
            let tail_ls = trailing_ls_of(self.segs, &pieces, false);
            if !self.has_content {
                let mut pre_trail = 0.0f32;
                if end != LineEnd::Wrap && self.b.style.inherited.white_space == makepad_web_css::WhiteSpace::Pre {
                    for p in pieces.iter().rev() {
                        match p.kind {
                            PieceKind::Text { space: true, collapsible: false, .. } if p.split != SPLIT_TAB => {
                                pre_trail += p.width;
                            }
                            PieceKind::Open(_) | PieceKind::Close(_) | PieceKind::OutOfFlow(_) => {}
                            _ => break,
                        }
                    }
                }
                let ls_adj = self.ls_adj_with(&pieces);
                let mut min_need = (needed + ls_adj - pre_trail - tail_ls).max(0.0);
                if let Some(&(n, w)) = soft.first().filter(|_| self.can_hyphenate()) {
                    min_need = min_need.min(self.hyphenated_width(ctx, &pieces, n, w));
                }
                // Non-wrapping lines (`pre`/`nowrap`) stay beside a float that leaves
                // positive room instead of shifting down below it.
                if wraps(&self.b.style) || self.avail <= EPS {
                    self.sync_band(min_need + self.width);
                }
            }
            self.place_hyphenated(ctx, pieces, soft, ov_breaks, pairs, needed, end);
        }
        for (child, owner) in deferred_floats {
            self.place_inline_float_now(ctx, child, owner);
        }
    }

    fn can_hyphenate(&self) -> bool {
        self.hyphenate_limit_lines.is_none_or(|limit| self.consecutive_hyphens < limit)
    }

    /// The hyphen shown when the line breaks after `like`.
    pub(crate) fn hyphen(&self, like: &Piece, ctx: &mut Ctx) -> Piece {
        let PieceKind::Text { .. } = like.kind else { return *like };
        Piece { hyphen_end: 0, ..self.text_piece(like, like.hyphen_start, like.hyphen_end, ctx) }
    }

    /// The hyphen and any inline boxes closing immediately after it remain
    /// on the line ending at this opportunity, including their end edges.
    fn hyphenated_width(&self, ctx: &mut Ctx, pieces: &[Piece], n: usize, width: f32) -> f32 {
        let marker = self.hyphen(&pieces[n - 1], ctx);
        let ls = trailing_ls_of(self.segs, std::slice::from_ref(&marker), false);
        let edges: f32 = pieces[n..].iter().take_while(|p| matches!(p.kind, PieceKind::Close(_)))
            .map(|p| p.width).sum();
        (width + edges + self.ls_adj_with(&pieces[..n]) + marker.width - ls).max(0.0)
    }

    /// While the chunk does not fit, breaks it at a soft hyphen, an overflow
    /// inter-span break, or inside splittable words. Then places the rest.
    pub(crate) fn place_hyphenated(
        &mut self,
        ctx: &mut Ctx,
        mut pieces: Vec<Piece>,
        mut soft: Vec<(usize, f32)>,
        mut ov_breaks: Vec<(usize, f32, u8)>,
        mut pairs: Vec<SplitPair>,
        mut needed: f32,
        end: LineEnd,
    ) {
        let mut tail_ls = trailing_ls_of(self.segs, &pieces, false) + self.fit_hang(ctx, &pieces, end == LineEnd::Last);
        let mut ls_adj = self.ls_adj_with(&pieces);
        while !soft.is_empty() && self.width + needed + ls_adj - tail_ls > self.room() + EPS {
            if !self.can_hyphenate() {
                if self.has_content && self.hyphenate_limit_lines != Some(0) {
                    self.finish_line(ctx, LineEnd::Wrap);
                    ls_adj = self.ls_adj_with(&pieces);
                    continue;
                }
                break;
            }
            let room = self.room() - self.width + EPS;
            let pick = match soft.iter().rposition(|&(n, w)| {
                self.hyphenated_width(ctx, &pieces, n, w) <= room
            }) {
                Some(i) => i,
                None if self.has_content => {
                    self.finish_line(ctx, LineEnd::Wrap);
                    ls_adj = self.ls_adj_with(&pieces);
                    let (n, w) = soft[0];
                    self.sync_band(self.hyphenated_width(ctx, &pieces, n, w));
                    continue;
                }
                None => 0,
            };
            let (n, w) = soft[pick];
            let close_count = pieces[n..].iter().take_while(|p| matches!(p.kind, PieceKind::Close(_))).count();
            Self::unjoin_at(&mut pieces, &mut pairs, n, n + close_count, &mut soft, &mut ov_breaks, &mut needed);
            let mut rest = pieces.split_off(n);
            let hyphen = self.hyphen(&pieces[n - 1], ctx);
            let w = w + rest[..close_count].iter().map(|p| p.width).sum::<f32>();
            for p in pieces.into_iter().chain([hyphen]).chain(rest.drain(..close_count)) {
                self.push_piece(p);
            }
            let consecutive = self.consecutive_hyphens.saturating_add(1);
            self.finish_line(ctx, LineEnd::Wrap);
            self.consecutive_hyphens = consecutive;
            pieces = rest;
            let shift = n + close_count;
            soft = soft[pick + 1..].iter().map(|&(i, x)| (i.saturating_sub(shift), x - w)).collect();
            ov_breaks = ov_breaks.into_iter().filter_map(|(i, x, d)| (i > shift).then(|| (i - shift, x - w, d))).collect();
            needed -= w;
            tail_ls = trailing_ls_of(self.segs, &pieces, false) + self.fit_hang(ctx, &pieces, end == LineEnd::Last);
            ls_adj = self.ls_adj_with(&pieces);
            let mut next_need = (needed + ls_adj - tail_ls).max(0.0);
            if let Some(&(sn, sw)) = soft.first().filter(|_| self.can_hyphenate()) {
                next_need = next_need.min(self.hyphenated_width(ctx, &pieces, sn, sw));
            }
            self.sync_band(next_need);
        }
        let has_non_space = pieces.iter().any(|p| match p.kind {
            PieceKind::Atomic { .. } => true,
            PieceKind::Text { start, end, space: false, .. } => start < end,
            _ => false,
        });
        // A collapsible word separator can provide the break before a run of
        // preserved Unicode spaces. Once that separator itself overflows, the
        // spaces start on the next line, where any trailing advance may hang.
        let after_word_space = !has_non_space && self.width > self.room() + EPS
            && pieces.iter().any(|p| matches!(p.kind, PieceKind::Text { space: true, hang_uncond: true, .. }))
            && {
                let mut tail = self.pieces.iter().rev().filter(|p| !p.dropped && match p.kind {
                    PieceKind::Text { start, end, .. } => start < end,
                    PieceKind::Atomic { .. } => true,
                    _ => false,
                });
                matches!(tail.next().map(|p| p.kind), Some(PieceKind::Text { space: true, collapsible: true, .. }))
                    && matches!(tail.next().map(|p| p.kind), Some(PieceKind::Text { space: false, .. } | PieceKind::Atomic { .. }))
            };
        if (needed > 0.0 || has_non_space || after_word_space) && self.width + needed + ls_adj - tail_ls > self.room() + EPS {
            if self.has_content {
                self.finish_line(ctx, LineEnd::Wrap);
                if pieces.iter().any(|p| p.split == SPLIT_TAB) {
                    needed = self.recompute_tabs(ctx, &mut pieces);
                }
                tail_ls = trailing_ls_of(self.segs, &pieces, false) + self.fit_hang(ctx, &pieces, end == LineEnd::Last);
                ls_adj = self.ls_adj_with(&pieces);
                self.sync_band((needed + ls_adj - tail_ls).max(0.0));
            }
            while !ov_breaks.is_empty() && self.width + needed + ls_adj - tail_ls > self.room() + EPS {
                let room = self.room() - self.width + EPS;
                // The fitting break of the lowest rank (outermost avoid box), the last
                // one of that rank.
                let pick = ov_breaks.iter().enumerate().filter(|&(_, &(n, w, _))| {
                    let hls = trailing_ls_of(self.segs, &pieces[..n], false);
                    w + self.ls_adj_with(&pieces[..n]) - hls <= room
                }).min_by_key(|&(i, &(_, _, d))| (d, std::cmp::Reverse(i))).map(|(i, _)| i);
                let pick = match pick {
                    Some(i) => i,
                    None if self.has_content => {
                        self.finish_line(ctx, LineEnd::Wrap);
                        ls_adj = self.ls_adj_with(&pieces);
                        self.sync_band((needed + ls_adj - tail_ls).max(0.0));
                        continue;
                    }
                    None => 0,
                };
                let (n, w, _) = ov_breaks[pick];
                Self::unjoin_at(&mut pieces, &mut pairs, n, n, &mut soft, &mut ov_breaks, &mut needed);
                let rest = pieces.split_off(n);
                for p in pieces {
                    self.push_piece(p);
                }
                self.finish_line(ctx, LineEnd::Wrap);
                pieces = rest;
                ov_breaks = ov_breaks[pick + 1..].iter().map(|&(i, x, d)| (i - n, x - w, d)).collect();
                needed -= w;
                tail_ls = trailing_ls_of(self.segs, &pieces, false) + self.fit_hang(ctx, &pieces, end == LineEnd::Last);
                ls_adj = self.ls_adj_with(&pieces);
                self.sync_band((needed + ls_adj - tail_ls).max(0.0));
            }
            if self.width + needed + ls_adj - tail_ls > self.room() + EPS
                && pieces.iter().any(|p| matches!(p.split, SPLIT_OVERFLOW | SPLIT_OVERFLOW_MIN))
            {
                return self.place_split(ctx, pieces);
            }
        }
        for p in pieces {
            self.push_piece(p);
        }
    }
}

/// The widths text ranges `start..cut` (font `font`, `lam_w` wide on its own) and `at..end`
/// (`next_font`, `alef_w`) take on one line, where a lam-alef the line may still split draws one
/// ligature: the first ends with the pair's lam side and the second starts with its alef side,
/// in one font (a word `overflow-wrap` split into graphemes, or two items an overflow-only or
/// hyphenation opportunity separates). Each takes half the pair's single query, plus what it
/// holds outside the pair at its own contextual width (`ل&shy;اب`: 3.5 and 3.5 + 10). Line
/// breaking and max-content sizing both measure the pair here.
pub(crate) fn join_split_pair(measurer: &mut dyn makepad_web_types::TextMeasurer, segs: &crate::inline_segs::Segs,
    (start, cut, font, lam_w): (usize, usize, usize, f32), (at, end, next_font, alef_w): (usize, usize, usize, f32)) -> Option<(f32, f32)> {
    let plan = &segs.joining;
    // Two items may intern equal fonts in slots of their own.
    let fonts = &segs.fonts;
    let l = plan.ligature_at(at).filter(|l| !l.shared && fonts[font].font == fonts[next_font].font
        && start <= l.lam.start && cut == l.alef.start && at == l.alef.start && l.alef.end <= end)?;
    let mut measure = |r: std::ops::Range<usize>| crate::inline_segs::measure_range(measurer, &fonts[font].font, segs, r, plan);
    let half = measure(l.lam.start..l.alef.end) / 2.0;
    let lam_w = if start < l.lam.start { lam_w - measure(l.lam.clone()) + half } else { half };
    let alef_w = if l.alef.end < end { alef_w - measure(l.alef.clone()) + half } else { half };
    Some((lam_w, alef_w))
}
