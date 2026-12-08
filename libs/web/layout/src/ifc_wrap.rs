//! Line-wrapping helpers for [`crate::ifc::Lines`]: chunk accumulation,
//! soft-hyphen breaking, `overflow-wrap` / `word-break: break-word` splitting,
//! and tab-stop recomputation. CSS Text 3 §8.2 letter-spacing boundary
//! adjustments live in the `ls` submodule (`ifc_ls.rs`).
#![forbid(unsafe_code)]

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
        let font = &self.segs.fonts[0];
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
            p.width = ctx.measurer.measure_width(&self.segs.fonts[font].font, &self.segs.buf[start..end]);
        }
        p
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

    pub(crate) fn recompute_tabs(&self, ctx: &mut Ctx, pieces: &mut [Piece]) -> f32 {
        let mut x = self.left + self.width;
        let mut total = 0.0;
        let mut trailing = 0.0;
        let half_ch = ctx.measurer.measure_width(&self.segs.fonts[0].font, "0") / 2.0;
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
                let rest = self.text_piece(&p, start, end, ctx);
                let ls_adj = self.ls_adj_with(std::slice::from_ref(&rest));
                let room = self.room() - self.width - ls_adj;
                let rest_ls = trailing_letter_spacing(&self.segs.fonts[font].font, &self.segs.buf[start..end]);
                if rest.width - rest_ls <= room + EPS {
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
                    let w = ctx.measurer.measure_width(font_spec, &text[..c1]);
                    let ls = trailing_letter_spacing(font_spec, &text[..c1]);
                    if w - ls > room + EPS {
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
        let font = &self.segs.fonts[0];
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
        let pieces = std::mem::take(&mut chunk.pieces);
        let soft = std::mem::take(&mut chunk.soft);
        let ov_breaks = std::mem::take(&mut chunk.ov_breaks);
        let deferred_floats = std::mem::take(&mut chunk.floats);
        let needed = chunk.width - chunk.trailing;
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
            self.place_hyphenated(ctx, pieces, soft, ov_breaks, needed, end);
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
        let PieceKind::Text { end, .. } = like.kind else { return *like };
        Piece { hyphen_end: 0, ..self.text_piece(like, end, like.hyphen_end, ctx) }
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
            let mut rest = pieces.split_off(n);
            let hyphen = self.hyphen(&pieces[n - 1], ctx);
            let close_count = rest.iter().take_while(|p| matches!(p.kind, PieceKind::Close(_))).count();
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
        if (needed > 0.0 || has_non_space) && self.width + needed + ls_adj - tail_ls > self.room() + EPS {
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
