#![forbid(unsafe_code)]
//! Finishing one inline line box: its height from the strut, inline boxes and atomics
//! (with top/bottom-aligned subtrees, CSS 2.1 §10.8.1), float avoidance, alignment and
//! the emission of its text runs and inline-box fragments.

use crate::bfc::{Ctx, EPS};
use crate::box_tree::InlineItem;
use crate::ifc::{Align, Edge, InlineBox, LineEnd, Lines, Piece, PieceKind};
use crate::ifc_wrap::{boundary_ls_adjustments, trailing_ls_of};
use crate::inline_segs::SPLIT_TAB;
use crate::line_ellipsis::apply_line_ellipsis;
use crate::paintable::{AbsPending, FragItem, FragLine, FragText};
use makepad_web_types::{Point, Rect};

#[path = "text_justify.rs"]
mod justify;

impl<'a, 's> Lines<'a, 's> {
    pub(crate) fn line_placement(&self, width: f32, gaps: usize) -> (f32, f32) {
        let (outer, factor) = self.group.map_or((0.0, 0.0),
            |(extent, factor)| ((self.avail - extent).max(0.0), factor));
        let free = self.avail - outer - width.max(0.0);
        if matches!(self.b.kind, crate::box_tree::BoxKind::RubyLevel(..)) && free > 0.0 {
            let (shift, extra) = match crate::text_hang::property(&self.b.style, makepad_web_css::PropId::RubyAlign) {
                Some("start") => (if self.ltr { 0.0 } else { free }, 0.0),
                Some("center") => (free * 0.5, 0.0),
                Some("space-between") if gaps > 0 => (0.0, free / gaps as f32),
                _ => {
                    let extra = free / (gaps + 1) as f32;
                    (extra * 0.5, extra)
                }
            };
            return (self.left + shift, extra);
        }
        let extra = if gaps > 0 { free.max(0.0) / gaps as f32 } else { 0.0 };
        let shift = if free < 0.0 {
            if self.ltr { 0.0 } else { free }
        } else {
            match self.align {
                Align::Right => free,
                Align::Center => free / 2.0,
                Align::Justify if extra == 0.0 && !self.ltr => free,
                Align::Left | Align::Justify => 0.0,
            }
        };
        (self.left + outer * factor + shift - self.left_hang, extra)
    }

    pub(crate) fn static_inline_start(&self) -> f32 {
        let indent = if self.line_indented { self.indent } else { 0.0 };
        if self.ltr { self.left + indent } else { self.left + self.avail - indent }
    }

    pub(crate) fn finish_line(&mut self, ctx: &mut Ctx, end: LineEnd) {
        let mut pieces = std::mem::take(&mut self.scratch_pieces);
        pieces.clear();
        std::mem::swap(&mut self.pieces, &mut pieces);
        let visible = self.has_content
            || end == LineEnd::Forced
            || pieces.iter().any(|p| match p.kind {
                PieceKind::Open(i) => {
                    let ib = &self.boxes[i];
                    if ib.ltr { ib.left > 0.0 || ib.margin_left != 0.0 } else { ib.right > 0.0 || ib.margin_right != 0.0 }
                }
                PieceKind::Close(i) => {
                    let ib = &self.boxes[i];
                    if ib.ltr { ib.right > 0.0 || ib.margin_right != 0.0 } else { ib.left > 0.0 || ib.margin_left != 0.0 }
                }
                _ => false,
            });
        self.has_content = false;
        self.atomic_height = 0.0;
        if !visible {
            // No line box: only the open inline boxes carry over and any out-of-flow
            // children anchor at the line's start edge.
            for p in &pieces {
                match p.kind {
                    PieceKind::Open(i) => self.open.push(i),
                    PieceKind::Close(_) => {
                        self.open.pop();
                    }
                    PieceKind::OutOfFlow(oof) => {
                        let x = if self.oof[oof].static_inline { self.static_inline_start() }
                            else if self.ltr { self.left } else { self.left + self.avail };
                        let mut abs = AbsPending::new(self.oof[oof], Point::new(x, self.y));
                        abs.rtl_static = !self.ltr;
                        abs.inline_owner = (p.owner > 0).then(|| self.boxes[p.owner].child);
                        abs.stacking_parent_order = self.inline_stacking_parent(p.owner);
                        self.inner.abs.push(abs);
                    }
                    _ => {}
                }
            }
            self.width = if self.line_indented { self.indent } else { 0.0 };
            self.scratch_pieces = pieces;
            return;
        }

        if self.first_line && end != LineEnd::Last {
            if let Some(split) = self.first_break {
                let (index, offset) = pieces.last().map_or((0, 0), |p| (p.seg_idx, match p.kind {
                    PieceKind::Text { end, .. } => end, _ => 0,
                }));
                let hyphenated = pieces.iter().rev().find(|p| !matches!(p.kind, PieceKind::Close(_)))
                    .is_some_and(|p| matches!(p.kind, PieceKind::Text { start, .. }
                        if self.segs.segs[p.seg_idx].hyphen_end != 0 && start == self.segs.segs[p.seg_idx].hyphen_start));
                split.set(Some(crate::ifc::first_line::Break { end, segment: index, offset, hyphenated }));
            }
        }
        self.consecutive_hyphens = 0;
        let indent = if self.line_indented { self.indent } else { 0.0 };
        let spaced = self.max_letter_spacing != 0.0;
        let available = self.avail - indent + if spaced { trailing_ls_of(self.segs, &pieces, false) } else { 0.0 };
        let (content_width, hung_left, _) = crate::ifc_wrap::resolve_line_hang(
            &mut pieces, available, end, !self.ltr);
        let mut width = indent + content_width;

        // The line's height: the strut, every inline box on the line and
        // every atomic box, each around its own baseline. Top/bottom-aligned
        // inline boxes form independent subtrees (CSS 2.1 §10.8.1).
        let segs = self.segs;
        let fonts = &segs.fonts;
        let (mut up, mut down) = (fonts[self.boxes[0].font].above, fonts[self.boxes[0].font].below);
        let (mut ruby_over, mut ruby_under) = (0.0f32, 0.0f32);
        let mut sub_bounds = std::mem::take(&mut self.sub_bounds);
        sub_bounds.clear();
        let has_subtrees = self.has_inline_subtrees;
        let mut extend_sub = |root: usize, a: f32, b: f32| {
            if let Some(entry) = sub_bounds.iter_mut().find(|e| e.0 == root) {
                entry.1 = entry.1.max(a);
                entry.2 = entry.2.max(b);
            } else {
                sub_bounds.push((root, a, b));
            }
        };
        for i in self.open.iter().copied().chain(pieces.iter().filter_map(|p| match p.kind {
            PieceKind::Open(i) => Some(i),
            _ => None,
        })) {
            let ib = &self.boxes[i];
            let f = &fonts[ib.font];
            if ib.subtree == 0 {
                up = up.max(f.above - ib.shift);
                down = down.max(f.below + ib.shift);
            } else {
                extend_sub(ib.subtree, f.above - ib.shift, f.below + ib.shift);
            }
        }
        for p in &pieces {
            if let PieceKind::Close(i) = p.kind {
                self.boxes[i].closed = true;
                continue;
            }
            if p.dropped {
                continue;
            }
            let ob = &self.boxes[p.owner];
            let (mut above, mut below, annotated) = match p.kind {
                PieceKind::Text { font, item, start, end, .. } if start < end => {
                    let f = &fonts[font];
                    if font != ob.font {
                        let owner_style = if p.owner == 0 { &self.b.style } else { &self.inner.children[ob.child].style };
                        if owner_style.inherited.line_height == makepad_web_css::LineHeight::Normal {
                            if ob.subtree == 0 {
                                up = up.max(f.above - ob.shift);
                                down = down.max(f.below + ob.shift);
                            } else {
                                extend_sub(ob.subtree, f.above - ob.shift, f.below + ob.shift);
                            }
                        }
                    }
                    // Ruby rows already have their own annotation geometry.
                    if matches!(self.b.kind, crate::box_tree::BoxKind::RubyLevel(..)) { continue; }
                    let InlineItem::Text { style, .. } = &self.b.inline[item] else { continue };
                    let Some((above, below)) = crate::ruby::emphasis_extents(style, &segs.buf[start..end],
                        f.font.size_px, f.ascent, f.descent) else { continue };
                    (above, below, Some(f))
                }
                PieceKind::Atomic { above, below, edge: Edge::None, .. } => {
                    let ruby = matches!(&self.b.inline[segs.segs[p.seg_idx].item], InlineItem::Atomic(column)
                        if matches!(column.kind, crate::box_tree::BoxKind::RubyColumn(_)));
                    (above, below, ruby.then_some(&fonts[ob.font]))
                }
                _ => continue,
            };
            // CSS Ruby 1 §3.6: identical lines must fit without overlapping.
            // Borrow only unused half-leading on the facing edge, keeping
            // the full ink extent for the next line's collision check.
            if let Some(base) = annotated {
                let strut = &fonts[self.boxes[0].font];
                if above > base.ascent { ruby_over = ruby_over.max(above - ob.shift); }
                if below > base.descent { ruby_under = ruby_under.max(below + ob.shift); }
                let free_above = (strut.above - strut.ascent.max(above)).max(0.);
                let free_below = (strut.below - strut.descent.max(below)).max(0.);
                above -= free_below;
                below -= free_above;
            }
            if ob.subtree == 0 {
                up = up.max(above - ob.shift);
                down = down.max(below + ob.shift);
            } else {
                extend_sub(ob.subtree, above - ob.shift, below + ob.shift);
            }
        }
        // A ruby annotation and an emphasis mark can each borrow half-leading,
        // but two facing annotations cannot occupy the same space.
        if let Some(edge) = self.ruby_under_edge {
            up = up.max(edge - self.y + ruby_over);
        }
        if let Some((child, _)) = self.initial_letter {
            let font = &fonts[self.boxes[0].font];
            let extra = (ruby_over - font.above).max(0.);
            if extra > 0. {
                // An over-annotation can occupy the space above a raised
                // initial's first line. Only the excess shifts the initial.
                let letter = &mut self.inner.children[child];
                let absorbed = extra.min(letter.style.initial_letter_raise(font.above + font.below));
                self.y -= absorbed;
                letter.pos.y += extra - absorbed;
                self.floats.adjust_initial(0., extra - absorbed);
            }
        }
        let natural = (up, down);
        let align_first = self.first_style.filter(|_| self.first_line).map(|fl| fl.pseudo.box_style.misc.vertical_align);
        let mut baseline_delta = 0.0;
        if let Some(makepad_web_css::VerticalAlign::Length(value)) = align_first {
            let outer = crate::inline_segs::font_info(ctx, &self.b.style);
            up = outer.above.max(up + value);
            down = outer.below.max(down - value);
            baseline_delta = -value;
        }
        if has_subtrees {
            for &(root, s_up, s_down) in &sub_bounds {
                let h = s_up + s_down;
                match self.boxes[root].edge {
                    Edge::Top => down = down.max(h - up),
                    Edge::Bottom => up = up.max(h - down),
                    Edge::None => {}
                }
            }
        }
        for p in &pieces {
            match p.kind {
                PieceKind::Atomic { height, edge: Edge::Top, .. } => down = down.max(height - up),
                PieceKind::Atomic { height, edge: Edge::Bottom, .. } => up = up.max(height - down),
                _ => {}
            }
        }
        let line_height = up + down;
        // A tall line box can overlap earlier floats starting below `self.y` (CSS 2.1 §9.5),
        // but must not be pushed down by floats placed below this line during this line itself.
        if !self.floats.exclusions.is_empty() {
            self.exclusion_band(line_height, width, true);
        } else if !self.floats.shelves.is_empty() {
            let mut fit_w = width;
            if end != LineEnd::Wrap && self.b.style.inherited.white_space == makepad_web_css::WhiteSpace::Pre {
                for p in pieces.iter().rev() {
                    if p.dropped || p.hung {
                        continue;
                    }
                    match p.kind {
                        PieceKind::Text { space: true, collapsible: false, .. } if p.split != SPLIT_TAB => {
                            fit_w -= p.width;
                        }
                        PieceKind::Open(_) | PieceKind::Close(_) => {}
                        _ => break,
                    }
                }
            }
            let (nl, na) = self.floats.band_for_line(self.origin, self.y, line_height, self.full_width, self.line_float_count);
            if (nl - self.left).abs() > EPS || (na - self.avail).abs() > EPS {
                if fit_w <= na + EPS {
                    (self.left, self.avail) = (nl, na);
                } else if na < self.avail - EPS {
                    (self.left, self.avail) = self.floats.fit_for_line(
                        self.origin, &mut self.y, line_height, self.full_width, fit_w, self.line_float_count,
                    );
                }
            }
        }
        let line_y = self.y;
        let baseline = line_y + match align_first {
            Some(makepad_web_css::VerticalAlign::Top) => natural.0,
            Some(makepad_web_css::VerticalAlign::Bottom) => line_height - natural.1,
            _ => up + baseline_delta,
        };
        self.ruby_under_edge = (ruby_under > 0.).then_some(baseline + ruby_under);
        let box_shift = |boxes: &[InlineBox], idx: usize| -> f32 {
            let ib = &boxes[idx];
            if ib.subtree == 0 || !has_subtrees {
                return ib.shift;
            }
            if let Some(&(_, s_up, s_down)) = sub_bounds.iter().find(|e| e.0 == ib.subtree) {
                let root_off = match boxes[ib.subtree].edge {
                    Edge::Top => line_y + s_up - baseline,
                    Edge::Bottom => line_y + line_height - s_down - baseline,
                    Edge::None => 0.0,
                };
                return ib.shift + root_off;
            }
            ib.shift
        };

        self.align_line(ctx, &pieces, &mut width, end);
        if matches!(self.b.kind, crate::box_tree::BoxKind::RubyLevel(..)) {
            self.align = match crate::text_hang::property(&self.b.style, makepad_web_css::PropId::RubyAlign) {
                Some("start" | "center") => Align::Left,
                _ => Align::Justify,
            };
        }
        // A block ellipsis can justify even a line ending in a preserved newline.
        // Leave word separators independently positionable for that second alignment.
        let clamp_justify = ctx.clamp.split_spaces && self.b.style.inherited.text_align == makepad_web_css::TextAlign::Justify;
        let justify = self.align == Align::Justify;
        let justifiable = if justify { self.justification(ctx, &mut pieces) } else { Vec::new() };
        // A justified line with nothing to expand: text falls back to start alignment,
        // while a line of only empty inline boxes is centered (CSS Text 3 §7.1).
        if justify && end != LineEnd::Wrap && justifiable.iter().all(|&n| n == 0)
            && crate::text_hang::property(&self.b.style, makepad_web_css::PropId::TextJustify) != Some("none") {
            let has_text = pieces.iter().any(|p| !p.dropped
                && matches!(p.kind, PieceKind::Text { start, end, .. } if end > start));
            self.align = if has_text { if self.ltr { Align::Left } else { Align::Right } } else { Align::Center };
        }
        let (mut items, line_soft_hyphens, non_hung_pen, end_ls, offset, shaping) = if let Some(bidi) = self.bidi {
            let box_shifts: Vec<f32> = (0..self.boxes.len()).map(|i| box_shift(&self.boxes, i)).collect();
            crate::bidi_line::emit_bidi_line(
                self, ctx, &pieces, bidi, line_y, baseline, line_height, &box_shifts, width, hung_left, &justifiable, clamp_justify,
            )
        } else {
            let (ls_adj, after_close_ls, trimmed_end_ls) = if spaced {
                boundary_ls_adjustments(&self.boxes, segs, &pieces)
            } else {
                (Vec::new(), Vec::new(), false)
            };
            let adj = ls_adj.iter().sum::<f32>() + after_close_ls.iter().sum::<f32>();
            let end_ls = if !spaced || trimmed_end_ls { 0.0 } else { trailing_ls_of(segs, &pieces, true) };
            let (offset, extra) = self.line_placement(width + adj - end_ls, justifiable.iter().sum());
            let mut pen = offset + if self.line_indented && self.ltr { self.indent } else { 0.0 };
            let mut non_hung_pen = pen;
            let mut items: Vec<FragItem> = Vec::new();
            let mut stack: Vec<(usize, usize, f32, bool)> = Vec::new();
            for &i in &self.open {
                let rtl_end = !self.boxes[i].ltr && self.boxes[i].closed;
                if rtl_end {
                    pen += self.boxes[i].margin_left;
                }
                items.push(FragItem::InlineBox { child: self.boxes[i].child, rect: Rect::ZERO });
                stack.push((i, items.len() - 1, pen, false));
                if rtl_end {
                    pen += self.boxes[i].left;
                    non_hung_pen = non_hung_pen.max(pen);
                }
            }
            let mut run: Option<(usize, FragText)> = None;
            let stretch_of = |idx: usize| extra * justifiable.get(idx).copied().unwrap_or(0) as f32;
            // Pieces that paint or a second alignment must place on their own end the run.
            let ends_run = |idx: usize, p: &Piece, space: bool| p.trimmed || stretch_of(idx) > 0.0
                || ls_adj.get(idx).is_some_and(|&s| s != 0.0) || (space && (p.split == SPLIT_TAB || clamp_justify));
            // The bytes of the run of text the piece at `first` starts.
            let run_len = |first: usize| {
                let mut len = 0;
                let mut run = None;
                for (idx, p) in pieces.iter().enumerate().skip(first).filter(|(_, p)| !p.dropped) {
                    let PieceKind::Text { item, start, end, font, space, .. } = p.kind else { break };
                    if start == end { continue }
                    let of = (item, fonts[font].font_id);
                    if *run.get_or_insert(of) != of || idx > first && (p.trimmed || p.autospace_before != 0.0) { break }
                    len += end - start;
                    if ends_run(idx, p, space) { break }
                }
                len
            };
            let mut line_soft_hyphens: Vec<(usize, usize, char)> = Vec::new();
            let (mut seen_inline, mut seen_content) = (!self.open.is_empty(), false);
            for (idx, p) in pieces.iter().copied().enumerate() {
                if p.dropped {
                    continue;
                }
                match p.kind {
                    PieceKind::Text { item, start, end, font, space, .. } => {
                        if start == end {
                            if p.hyphen_end > p.hyphen_start {
                                if let Some((_, t)) = &run {
                                    if let Some(hch) = segs.buf[p.hyphen_start..p.hyphen_end].chars().next() {
                                        line_soft_hyphens.push((items.len(), t.text.len(), hch));
                                    }
                                }
                            }
                            continue;
                        }
                        seen_inline = true;
                        seen_content = true;
                        let stretch = stretch_of(idx);
                        let spacing = ls_adj.get(idx).copied().unwrap_or(0.0);
                        let w = p.width + stretch + spacing;
                        if !self.ltr && p.hung {
                            if let Some((_, t)) = run.take() {
                                items.push(FragItem::Text(t));
                            }
                            continue;
                        }
                        // Paint and range geometry need the trimmed cell's own origin and extent.
                        if p.trimmed || p.autospace_before != 0.0 {
                            if let Some((_, t)) = run.take() { items.push(FragItem::Text(t)); }
                            pen += p.autospace_before;
                        }
                        let text = &segs.buf[start..end];
                        match &mut run {
                            Some((of, t)) if *of == item && t.font_id == fonts[font].font_id => {
                                t.text.push_str(text);
                                t.rect.width += w;
                            }
                            other => {
                                if let Some((_, t)) = other.take() {
                                    items.push(FragItem::Text(t));
                                }
                                if let InlineItem::Text { style, node, decoration, .. } = &self.b.inline[item] {
                                    let (color, decoration) = self.line_text_paint(style, *decoration);
                                    let f = &fonts[font];
                                    let owner = &self.boxes[p.owner];
                                    let eff = box_shift(&self.boxes, p.owner);
                                    let mut run_text = String::with_capacity(run_len(idx));
                                    run_text.push_str(text);
                                    *other = Some((
                                        item,
                                        FragText {
                                            node: *node,
                                            owner: (p.owner != 0).then_some(owner.child),
                                            rect: Rect::new(
                                                pen,
                                                baseline + eff - f.ascent,
                                                w,
                                                f.ascent + f.descent,
                                            ),
                                            text: run_text,
                                            font_id: f.font_id,
                                            color,
                                            decoration,
                                            logical_idx: 0,
                                            rtl_visual: false,
                                            combined: false,
                                            trimmed: p.trimmed,
                                        },
                                    ));
                                }
                            }
                        }
                        if p.hyphen_end > p.hyphen_start {
                            if let Some((_, t)) = &run {
                                if let Some(hch) = segs.buf[p.hyphen_start..p.hyphen_end].chars().next() {
                                    line_soft_hyphens.push((items.len(), t.text.len(), hch));
                                }
                            }
                        }
                        pen += w;
                        if !p.hung {
                            non_hung_pen = pen;
                        }
                        if ends_run(idx, &p, space) {
                            if let Some((_, t)) = run.take() {
                                items.push(FragItem::Text(t));
                            }
                        }
                    }
                    PieceKind::Open(i) => {
                        seen_inline = true;
                        let ib = &self.boxes[i];
                        if if ib.ltr { ib.left > 0.0 || ib.margin_left != 0.0 } else { ib.right > 0.0 || ib.margin_right != 0.0 } {
                            seen_content = true;
                        }
                        if let Some((_, t)) = run.take() {
                            items.push(FragItem::Text(t));
                        }
                        let has_left = ib.ltr || ib.closed;
                        if has_left {
                            pen += self.boxes[i].margin_left;
                        }
                        items.push(FragItem::InlineBox { child: self.boxes[i].child, rect: Rect::ZERO });
                        stack.push((i, items.len() - 1, pen, true));
                        if has_left {
                            pen += self.boxes[i].left;
                            non_hung_pen = non_hung_pen.max(pen);
                        }
                        self.open.push(i);
                    }
                    PieceKind::Close(_) => {
                        let spacing = after_close_ls.get(idx).copied().unwrap_or(0.0);
                        if let Some((_, t)) = run.take() {
                            items.push(FragItem::Text(t));
                        }
                        if let Some(top) = stack.pop() {
                            let has_right = self.boxes[top.0].ltr || top.3;
                            let r_edge = if has_right { self.boxes[top.0].right } else { 0.0 };
                            let mr = if has_right { self.boxes[top.0].margin_right } else { 0.0 };
                            let hung_r = non_hung_pen.max(self.left + self.avail) + r_edge;
                            pen += r_edge;
                            let eff = box_shift(&self.boxes, top.0);
                            if pen > hung_r + EPS {
                                let cap = hung_r.max(top.2);
                                let cur = self.boxes[top.0].scroll_max_right;
                                self.boxes[top.0].scroll_max_right = Some(cur.map_or(cap, |v| v.max(cap)));
                            }
                            self.close_fragment((top.0, top.1, top.2), top.3, true, pen, baseline, eff, &mut items);
                            pen += mr + spacing;
                            non_hung_pen = non_hung_pen.max(pen.min(non_hung_pen + r_edge + mr + spacing));
                        } else {
                            pen += spacing;
                        }
                        self.open.pop();
                    }
                    PieceKind::Atomic { child, above, height, edge, .. } => {
                        seen_inline = true;
                        seen_content = true;
                        if let Some((_, t)) = run.take() {
                            items.push(FragItem::Text(t));
                        }
                        let top = match edge {
                            Edge::Top => self.y,
                            Edge::Bottom => self.y + line_height - height,
                            Edge::None => baseline + box_shift(&self.boxes, p.owner) - above,
                        };
                        let f = &mut self.inner.children[child];
                        f.pos = Point::new(pen + f.margin.left, top + f.margin.top);
                        items.push(FragItem::Atomic { child });
                        pen += p.width + ls_adj.get(idx).copied().unwrap_or(0.0) + extra * justifiable.get(idx).copied().unwrap_or(0) as f32;
                        non_hung_pen = pen;
                    }
                    PieceKind::OutOfFlow(oof) => {
                        let child = self.oof[oof];
                        let (x, y) = if !child.static_inline {
                            (if self.ltr { 0.0 } else { self.full_width }, if seen_content { self.y + line_height } else { line_y })
                        } else {
                            let sx = if !seen_inline && p.owner == 0 {
                                self.static_inline_start()
                            } else if self.ltr { pen } else { self.left + self.avail - (pen - offset) };
                            (sx, line_y)
                        };
                        let mut abs = AbsPending::new(child, Point::new(x, y));
                        abs.rtl_static = !self.ltr;
                        abs.inline_owner = (p.owner > 0).then(|| self.boxes[p.owner].child);
                        abs.stacking_parent_order = self.inline_stacking_parent(p.owner);
                        self.inner.abs.push(abs);
                    }
                }
            }
            if let Some((_, t)) = run.take() {
                items.push(FragItem::Text(t));
            }
            let hung_end = non_hung_pen.max(self.left + self.avail);
            while let Some(top) = stack.pop() {
                let rtl_start = !self.boxes[top.0].ltr && top.3;
                let r_edge = if rtl_start { self.boxes[top.0].right } else { 0.0 };
                let mr = if rtl_start { self.boxes[top.0].margin_right } else { 0.0 };
                pen += r_edge;
                let eff = box_shift(&self.boxes, top.0);
                if pen > hung_end + r_edge + EPS {
                    let cap = (hung_end + r_edge).max(top.2);
                    let cur = self.boxes[top.0].scroll_max_right;
                    self.boxes[top.0].scroll_max_right = Some(cur.map_or(cap, |v| v.max(cap)));
                }
                self.close_fragment((top.0, top.1, top.2), top.3, false, pen, baseline, eff, &mut items);
                pen += mr;
            }
            (items, line_soft_hyphens, non_hung_pen, end_ls, offset, None)
        };
        let marker_font = (self.ellipsize_overflow && self.first_line && self.first_style.is_some())
            .then(|| crate::inline_segs::font_info(ctx, &self.b.style));
        // What `text-overflow` cuts, it cuts at a visual edge: the records learn which.
        let mut shaping = shaping;
        let before = if self.ellipsize_overflow { crate::paintable::before_cuts(&items, shaping.as_deref()) } else { Vec::new() };
        apply_line_ellipsis(
            ctx,
            &self.b.style,
            self.ltr,
            self.ellipsize_overflow,
            self.b.style.inherited.color,
            0.0,
            (self.left, self.avail, offset + self.left_hang, non_hung_pen - self.right_hang, end_ls),
            baseline,
            marker_font.as_ref().unwrap_or(&self.segs.fonts[self.boxes[0].font]),
            &mut items,
            &self.inner.children,
            &mut self.boxes,
            &mut self.closed,
        );
        if self.ellipsize_overflow {
            crate::paintable::rerecord_cuts(ctx, &mut shaping, &before, &items, &self.b.style, !self.ltr);
        }
        self.inner.lines.push(FragLine {
            rect: Rect::new(self.left, self.y, self.avail.max(non_hung_pen - self.left), line_height),
            avail: self.avail,
            baseline,
            items,
            soft_hyphens: line_soft_hyphens,
            shaping,
            projection: None,
        });
        if let Some(c) = self.para_lines.last_mut() {
            *c += 1;
        }
        if self.inner.first_baseline.is_none() {
            self.inner.first_baseline = Some(baseline);
        }
        self.inner.last_baseline = Some(baseline);
        if self.floats.exclusions.is_empty() {
            self.y += line_height;
        } else if let Some(next) = self.next_span.filter(|_| end == LineEnd::Wrap) {
            self.span_index = next;
            self.span_height = self.span_height.max(line_height);
        } else {
            self.y += self.span_height.max(line_height);
            self.span_height = 0.;
            self.span_index = 0;
        }
        if let Some((child, adjustment)) = self.initial_letter.take() {
            self.floats.adjust_initial(-adjustment, 0.);
            let style = &self.inner.children[child].style;
            if style.inherited.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::InitialLetterWrap)) == Some("first") {
                self.floats.end_initial_contour();
            }
        }
        self.first_line = false;
        let next_forced = end == LineEnd::Forced;
        self.line_indented = (self.indent_each_line && next_forced) ^ self.indent_hanging;
        self.width = if self.line_indented { self.indent } else { 0.0 };
        self.line_float_count = self.floats.shelves.len();
        self.sync_band(0.0);
        pieces.clear();
        self.scratch_pieces = pieces;
        self.sub_bounds = sub_bounds;
    }
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LineItem, PaintableTree};
    use makepad_web_css::{BoxStyle, ComputedStyle, Display, VerticalAlign, WhiteSpace};
    use makepad_web_types::{FixedTextMeasurer, FontSpec, Rect, Size};
    use std::sync::Arc;

    fn style(display: Display, size: f32, vertical_align: VerticalAlign) -> ComputedStyle {
        let mut s = ComputedStyle { box_style: BoxStyle { display, ..Default::default() }.with_misc(|g| g.vertical_align = vertical_align), ..Default::default() };
        let inh = Arc::make_mut(&mut s.inherited);
        (inh.font_size, inh.white_space) = (size, WhiteSpace::Pre);
        s
    }

    /// A 20px `vertical-align: top` span: an inline subtree taller than the 10px strut.
    fn top_span(id: u32) -> LayoutInputNode {
        LayoutInputNode::element(id, "span", style(Display::Inline, 20.0, VerticalAlign::Top), vec![LayoutInputNode::text(id + 1, "cd")])
    }

    type Item = (String, Rect, Option<FontSpec>);

    /// Each line of the root block: its height and its items relative to the line box. Sizes
    /// 10 and 20 keep every coordinate an integer, so the subtraction is exact.
    fn lines(children: Vec<LayoutInputNode>) -> Vec<(f32, Vec<Item>)> {
        let root = LayoutInputNode::element(1, "div", style(Display::Block, 10.0, VerticalAlign::Baseline), children);
        let tree: PaintableTree = compute_layout(&root, Size::new(400.0, 400.0), &mut FixedTextMeasurer);
        tree.nodes[0].lines.iter().map(|line| {
            let rel = |r: Rect| Rect::new(r.x - line.rect.x, r.y - line.rect.y, r.width, r.height);
            (line.rect.height, line.items.iter().map(|item| match item {
                LineItem::Text(t) => (t.text.clone(), rel(t.rect), Some(tree.fragment_font(t).clone())),
                LineItem::InlineBox { rect, .. } => ("<box>".into(), rel(*rect), None),
                LineItem::Atomic { .. } => ("<atomic>".into(), Rect::ZERO, None),
            }).collect())
        }).collect()
    }

    /// The text runs `(text, x)` of each line of a 60px root block of 10px text (6px advances).
    fn runs(align: makepad_web_css::TextAlign, rtl: bool, ws: WhiteSpace, justify_all: bool, text: &str) -> Vec<Vec<(String, f32)>> {
        let mut st = style(Display::Block, 10.0, VerticalAlign::Baseline);
        let inh = Arc::make_mut(&mut st.inherited);
        (inh.white_space, inh.text_align) = (ws, align);
        if rtl {
            inh.direction = makepad_web_css::Direction::Rtl;
        }
        if justify_all {
            inh.ext = Some(Arc::new(makepad_web_css::style_ext::InheritedExt { text_align_css: Some("justify-all"), ..Default::default() }));
        }
        let root = LayoutInputNode::element(1, "div", st, vec![LayoutInputNode::text(2, text)]);
        let tree: PaintableTree = compute_layout(&root, Size::new(60.0, 400.0), &mut FixedTextMeasurer);
        tree.nodes[0].lines.iter().map(|line| line.items.iter().filter_map(|i| match i {
            LineItem::Text(t) => Some((t.text.clone(), t.rect.x - line.rect.x)),
            _ => None,
        }).collect()).collect()
    }

    fn x_of(line: &[(String, f32)], text: &str) -> f32 {
        let same = |r: &&(String, f32)| if text.trim().is_empty() { r.0 == text } else { r.0.trim() == text };
        line.iter().find(same).unwrap_or_else(|| panic!("{text:?} in {line:?}")).1
    }

    #[test]
    fn pre_wrap_rtl_trailing_spaces_hang_without_shifting_center_or_end() {
        use makepad_web_css::TextAlign as T;
        // "AAAA" (24px) and three preserved spaces that hang at the wrap; "BBBBBBBB" wraps.
        let text = "AAAA   BBBBBBBB";
        let start = runs(T::Start, true, WhiteSpace::PreWrap, false, text);
        assert_eq!(x_of(&start[0], "AAAA"), 36.0, "rtl start: flush right");
        let center = runs(T::Center, true, WhiteSpace::PreWrap, false, text);
        assert_eq!(x_of(&center[0], "AAAA"), 18.0, "center: the hanging spaces do not shift the text");
        let end = runs(T::End, true, WhiteSpace::PreWrap, false, text);
        assert_eq!(x_of(&end[0], "AAAA"), 0.0, "rtl end: flush left");
        assert_eq!(x_of(&end[0], "   "), -18.0, "rtl end: the spaces hang outside the left (line-end) edge");
        let ltr_end = runs(T::End, false, WhiteSpace::PreWrap, false, text);
        assert_eq!(x_of(&ltr_end[0], "AAAA"), 36.0, "ltr end: the spaces hang past the right edge");
        for lines in [&start, &center, &end, &ltr_end] {
            assert_eq!(lines[1].len(), 1, "the second line holds only the wrapped word");
        }
    }

    #[test]
    fn text_align_match_parent_and_justify_all() {
        use makepad_web_css::TextAlign as T;
        // `match-parent` computes to a physical side against the parent's direction in the
        // cascade; layout honours that side whatever the element's own direction.
        assert_eq!(x_of(&runs(T::Left, true, WhiteSpace::Normal, false, "AA")[0], "AA"), 0.0, "left in rtl");
        assert_eq!(x_of(&runs(T::Right, false, WhiteSpace::Normal, false, "AA")[0], "AA"), 48.0, "right in ltr");
        assert_eq!(x_of(&runs(T::Start, true, WhiteSpace::Normal, false, "AA")[0], "AA"), 48.0, "start in rtl");
        // justify leaves the last line start-aligned; justify-all justifies it too.
        let justify = runs(T::Justify, false, WhiteSpace::Normal, false, "AAA BB CC AA BB");
        let all = runs(T::Justify, false, WhiteSpace::Normal, true, "AAA BB CC AA BB");
        assert_eq!(justify.len(), 2);
        assert_eq!((x_of(&justify[0], "AAA"), x_of(&justify[0], "CC")), (0.0, 48.0), "first line justified");
        assert_eq!(justify[1], [("AA BB".to_string(), 0.0)], "justify: last line start aligned, unexpanded");
        assert_eq!(x_of(&all[1], "BB"), 48.0, "justify-all: last line justified");
        // Nothing to expand: a single word falls back to start, not center.
        assert_eq!(x_of(&runs(T::Justify, false, WhiteSpace::Normal, true, "AA")[0], "AA"), 0.0, "single word: start");
    }

    #[test]
    fn ifc_scratch_buffers_produce_bit_identical_fragments() {
        let text = LayoutInputNode::text;
        // Fresh buffers: each kind of line alone in its own inline formatting context.
        let tall = lines(vec![text(2, "ab "), top_span(3), text(5, " ef")]);
        let plain = lines(vec![text(2, "ab cd ef")]);
        assert_eq!((tall.len(), plain.len()), (1, 1));
        assert_eq!((tall[0].0, plain[0].0), (24.0, 12.0), "the top-aligned subtree sets the tall line's height");

        // Reused buffers: the same lines, alternating, in one IFC that has inline subtrees. A stale
        // piece or subtree bound carried into the next line would change its height or fragments.
        let mixed = lines(vec![
            text(2, "ab "), top_span(3), text(5, " ef\nab cd ef\nab "), top_span(6), text(8, " ef\nab cd ef"),
        ]);
        assert_eq!(mixed, [tall[0].clone(), plain[0].clone(), tall[0].clone(), plain[0].clone()]);

        // And in an IFC with no inline subtrees at all (the skipped subtree pass).
        let repeated = lines(vec![text(2, "ab cd ef\nab cd ef\nab cd ef")]);
        assert_eq!(repeated, vec![plain[0].clone(); 3]);
    }
}
