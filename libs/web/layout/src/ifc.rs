//! Inline layout: white-space collapsing, greedy line breaking measured
//! through the caller's `TextMeasurer`, vertical alignment inside the line
//! and `text-align`.
//!
//! The inline items of a block are first cut into measured segments (cached
//! on the box, as they do not depend on the available width), then placed
//! into lines chunk by chunk, a chunk being what lies between two break
//! opportunities.

use crate::bfc::{FloatContext, place_inline_float, box_edges, layout_box, Constraint, Ctx, Inner, WidthMode, EPS};
use crate::box_tree::{BoxKind, BoxNode, InlineItem};
use crate::paintable::{AbsPending, Frag, FragItem, FragLine, FragText, PaintContent};
use makepad_web_css::{Direction, Overflow, TextAlign, TextOverflow, VerticalAlign, WhiteSpace};
use makepad_web_types::{Point, Rect, Size};
use crate::inline_segs::*;
pub(crate) use crate::inline_segs::Segs;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    None,
    Top,
    Bottom,
}

#[derive(Clone, Copy)]
enum PieceKind {
    Text { item: usize, start: usize, end: usize, font: usize, space: bool, collapsible: bool },
    Open(usize),
    Close(usize),
    /// `above` and `below` are the extents of the margin box around the
    /// baseline of the owning inline box.
    Atomic { child: usize, above: f32, below: f32, height: f32, edge: Edge },
}

#[derive(Clone, Copy)]
struct Piece {
    kind: PieceKind,
    width: f32,
    /// The inline box the piece sits in (index into `Lines::boxes`).
    owner: usize,
    split: u8,
    dropped: bool,
    /// See `Seg::hyphen_end`.
    hyphen_end: usize,
}

/// An inline box (`boxes[0]` stands for the block container itself).
struct InlineBox {
    /// Index of its fragment in the container's children.
    child: usize,
    font: usize,
    /// How far its baseline lies below the container's.
    shift: f32,
    margin_left: f32,
    margin_right: f32,
    /// Border plus padding on each side.
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    /// The union of its fragments so far.
    rect: Option<Rect>,
}

#[derive(Default)]
struct Chunk {
    pieces: Vec<Piece>,
    width: f32,
    /// Width of a trailing space that can hang outside the line.
    trailing: f32,
    /// Soft hyphens inside the chunk: the pieces before each, and their width.
    soft: Vec<(usize, f32)>,
}

impl Chunk {
    fn push(&mut self, p: Piece, item: &InlineItem<'_>) {
        self.width += p.width;
        match p.kind {
            PieceKind::Text { space: true, .. }
                if matches!(item, InlineItem::Text { style, .. } if style.inherited.white_space != WhiteSpace::BreakSpaces) =>
            {
                self.trailing = p.width;
            }
            PieceKind::Close(_) => {}
            _ => self.trailing = 0.0,
        }
        self.pieces.push(p);
        if p.hyphen_end > 0 {
            self.soft.push((self.pieces.len(), self.width));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineEnd {
    Wrap,
    Forced,
    Last,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Right,
    Center,
    Justify,
}

struct Lines<'a, 's> {
    b: &'a BoxNode<'a>,
    segs: &'s Segs,
    avail: f32,
    /// The width lines wrap at when it is less than `avail`, which they
    /// are aligned in (`text-wrap: balance`).
    wrap: f32,
    floats: &'s mut FloatContext,
    origin: Point,
    full_width: f32,
    left: f32,
    align: Align,
    ellipsize_overflow: bool,
    indent: f32,
    inner: Inner<'a>,
    boxes: Vec<InlineBox>,
    /// Inline box and item slot for each fragment closed on this line.
    closed: Vec<(usize, usize)>,
    /// The inline boxes open where the current line starts, outermost first.
    open: Vec<usize>,
    pieces: Vec<Piece>,
    width: f32,
    has_content: bool,
    first_line: bool,
    y: f32,
}

fn union(a: Option<Rect>, b: Rect) -> Rect {
    let Some(a) = a else {
        return b;
    };
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

/// Keep the longest fitting UTF-8 prefix, measuring it in its own font.
fn trim_text(ctx: &mut Ctx, t: &mut FragText, room: f32) {
    let (mut lo, mut hi) = (0, t.text.len());
    let mut width = 0.0;
    while lo < hi {
        let mid = t.text.ceil_char_boundary(lo + (hi - lo).div_ceil(2));
        let measured = ctx.measurer.measure_width(&t.font, &t.text[..mid]);
        if measured <= room {
            lo = mid;
            width = measured;
        } else {
            hi = t.text.floor_char_boundary(mid - 1);
        }
    }
    t.text.truncate(lo);
    t.rect.width = width;
}

impl<'a, 's> Lines<'a, 's> {
    fn sync_band(&mut self, need: f32) {
        let font = &self.segs.fonts[0];
        (self.left, self.avail) = self.floats.fit(self.origin, &mut self.y, font.above + font.below, self.full_width, need);
    }

    fn room(&self) -> f32 {
        self.avail.min(self.wrap)
    }

    fn push_piece(&mut self, p: Piece) {
        match p.kind {
            PieceKind::Text { space: true, collapsible: true, .. } => {
                if !self.has_content {
                    // A collapsible space at the start of a line goes away.
                    return;
                }
            }
            PieceKind::Text { .. } | PieceKind::Atomic { .. } => self.has_content = true,
            PieceKind::Open(_) | PieceKind::Close(_) => {}
        }
        self.width += p.width;
        self.pieces.push(p);
    }

    fn text_piece(&self, like: &Piece, start: usize, end: usize, ctx: &mut Ctx) -> Piece {
        let mut p = *like;
        if let PieceKind::Text { item, font, space, collapsible, .. } = like.kind {
            p.kind = PieceKind::Text { item, start, end, font, space, collapsible };
            p.width = ctx.measurer.measure_width(&self.segs.fonts[font].font, &self.segs.buf[start..end]);
        }
        p
    }

    /// Places pieces one by one, cutting splittable words where the line ends.
    fn place_split(&mut self, ctx: &mut Ctx, pieces: Vec<Piece>) {
        for p in pieces {
            let (mut start, end, font) = match p.kind {
                PieceKind::Text { start, end, font, space: false, .. } if p.split != SPLIT_NONE => {
                    (start, end, font)
                }
                _ => {
                    self.push_piece(p);
                    continue;
                }
            };
            loop {
                let rest = self.text_piece(&p, start, end, ctx);
                let room = self.room() - self.width;
                if rest.width <= room + EPS {
                    self.push_piece(rest);
                    break;
                }
                let segs = self.segs;
                let text = &segs.buf[start..end];
                let mut used = 0.0;
                let mut cut = 0;
                for (i, ch) in text.char_indices() {
                    let next = i + ch.len_utf8();
                    used += ctx.measurer.measure_width(&segs.fonts[font].font, &text[i..next]);
                    if used > room + EPS {
                        break;
                    }
                    cut = next;
                }
                if cut == 0 {
                    if self.has_content {
                        self.finish_line(ctx, LineEnd::Wrap);
                        continue;
                    }
                    // An empty line takes at least one character.
                    cut = text.chars().next().map_or(text.len(), char::len_utf8);
                }
                if cut >= text.len() {
                    self.push_piece(rest);
                    break;
                }
                let head = self.text_piece(&p, start, start + cut, ctx);
                self.push_piece(head);
                self.finish_line(ctx, LineEnd::Wrap);
                start += cut;
            }
        }
    }

    /// Puts a chunk on the current line, or on the next when it does not fit.
    fn commit(&mut self, ctx: &mut Ctx, chunk: &mut Chunk) {
        if chunk.pieces.is_empty() {
            return;
        }
        let pieces = std::mem::take(&mut chunk.pieces);
        let soft = std::mem::take(&mut chunk.soft);
        let needed = chunk.width - chunk.trailing;
        (chunk.width, chunk.trailing) = (0.0, 0.0);
        if !self.has_content { self.sync_band(needed + self.width) }
        self.place_hyphenated(ctx, pieces, soft, needed);
    }

    /// The hyphen shown when the line breaks after `like`.
    fn hyphen(&self, like: &Piece, ctx: &mut Ctx) -> Piece {
        let PieceKind::Text { end, .. } = like.kind else { return *like };
        Piece { hyphen_end: 0, ..self.text_piece(like, end, like.hyphen_end, ctx) }
    }

    /// While the chunk does not fit, breaks it at a soft hyphen: the last
    /// whose hyphen fits on the line, else on the next line; an empty line
    /// that fits none breaks at the first and overflows. Then places the rest.
    fn place_hyphenated(&mut self, ctx: &mut Ctx, mut pieces: Vec<Piece>, mut soft: Vec<(usize, f32)>, mut needed: f32) {
        while !soft.is_empty() && self.width + needed > self.room() + EPS {
            let room = self.room() - self.width + EPS;
            let pick = match soft.iter().rposition(|&(n, w)| w + self.hyphen(&pieces[n - 1], ctx).width <= room) {
                Some(i) => i,
                None if self.has_content => {
                    self.finish_line(ctx, LineEnd::Wrap);
                    self.sync_band(needed);
                    continue;
                }
                None => 0,
            };
            let (n, w) = soft[pick];
            let rest = pieces.split_off(n);
            let hyphen = self.hyphen(&pieces[n - 1], ctx);
            for p in pieces.into_iter().chain([hyphen]) {
                self.push_piece(p);
            }
            self.finish_line(ctx, LineEnd::Wrap);
            pieces = rest;
            soft = soft[pick + 1..].iter().map(|&(i, x)| (i - n, x - w)).collect();
            needed -= w;
            self.sync_band(needed);
        }
        if self.width + needed > self.room() + EPS {
            if pieces.iter().any(|p| p.split == SPLIT_ALL) {
                return self.place_split(ctx, pieces);
            }
            if self.has_content {
                self.finish_line(ctx, LineEnd::Wrap);
                self.sync_band(needed);
            }
            if self.width + needed > self.room() + EPS && pieces.iter().any(|p| p.split == SPLIT_OVERFLOW) {
                return self.place_split(ctx, pieces);
            }
        }
        for p in pieces {
            self.push_piece(p);
        }
    }

    fn close_fragment(&mut self, top: (usize, usize, f32), pen: f32, baseline: f32, items: &mut [FragItem]) {
        let (index, slot, x0) = top;
        let segs = self.segs;
        let ib = &mut self.boxes[index];
        let f = &segs.fonts[ib.font];
        let rect = Rect::new(
            x0,
            baseline + ib.shift - f.ascent - ib.top,
            pen - x0,
            f.ascent + f.descent + ib.top + ib.bottom,
        );
        items[slot] = FragItem::InlineBox { child: ib.child, rect };
        if self.ellipsize_overflow {
            self.closed.push((index, slot));
        } else {
            ib.rect = Some(union(ib.rect, rect));
        }
    }

    fn finish_line(&mut self, ctx: &mut Ctx, end: LineEnd) {
        let mut pieces = std::mem::take(&mut self.pieces);
        let visible = self.has_content
            || end == LineEnd::Forced
            || pieces.iter().any(|p| matches!(p.kind, PieceKind::Open(_) | PieceKind::Close(_)) && p.width > 0.0);
        let mut width = self.width;
        self.has_content = false;
        if !visible {
            // No line box: only the open inline boxes carry over.
            for p in &pieces {
                match p.kind {
                    PieceKind::Open(i) => self.open.push(i),
                    PieceKind::Close(_) => {
                        self.open.pop();
                    }
                    _ => {}
                }
            }
            self.width = if self.first_line { self.indent } else { 0.0 };
            return;
        }

        // A collapsible space at the end of the line goes away.
        for p in pieces.iter_mut().rev() {
            match p.kind {
                PieceKind::Open(_) | PieceKind::Close(_) => {}
                PieceKind::Text { space: true, collapsible: true, .. } => {
                    width -= p.width;
                    p.dropped = true;
                }
                _ => break,
            }
        }

        // The line's height: the strut, every inline box on the line and
        // every atomic box, each around its own baseline.
        let segs = self.segs;
        let fonts = &segs.fonts;
        let (mut up, mut down) = (fonts[0].above, fonts[0].below);
        let mut extend = |ib: &InlineBox| {
            let f = &fonts[ib.font];
            up = up.max(f.above - ib.shift);
            down = down.max(f.below + ib.shift);
        };
        for &i in &self.open {
            extend(&self.boxes[i]);
        }
        for p in &pieces {
            if let PieceKind::Open(i) = p.kind {
                extend(&self.boxes[i]);
            }
        }
        for p in &pieces {
            if let PieceKind::Atomic { above, below, edge: Edge::None, .. } = p.kind {
                let shift = self.boxes[p.owner].shift;
                up = up.max(above - shift);
                down = down.max(below + shift);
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
        let baseline = self.y + up;

        let free = self.avail - width;
        let gaps = pieces
            .iter()
            .filter(|p| !p.dropped && matches!(p.kind, PieceKind::Text { space: true, collapsible: true, .. }))
            .count();
        let extra = if self.align == Align::Justify && end == LineEnd::Wrap && free > 0.0 && gaps > 0 {
            free / gaps as f32
        } else {
            0.0
        };
        let offset = self.left + match self.align {
            Align::Right => free.max(0.0),
            Align::Center => (free / 2.0).max(0.0),
            Align::Left | Align::Justify => 0.0,
        };
        let mut pen = offset + if self.first_line { self.indent } else { 0.0 };

        let mut items: Vec<FragItem> = Vec::new();
        // The inline box fragments open at the pen: box, item slot, start x.
        let mut stack: Vec<(usize, usize, f32)> = Vec::new();
        for &i in &self.open {
            items.push(FragItem::InlineBox { child: self.boxes[i].child, rect: Rect::ZERO });
            stack.push((i, items.len() - 1, pen));
        }
        let mut run: Option<(usize, FragText)> = None;
        for p in pieces {
            if p.dropped {
                continue;
            }
            match p.kind {
                PieceKind::Text { item, start, end, font, space, collapsible } => {
                    let stretch = if space && collapsible { extra } else { 0.0 };
                    let w = p.width + stretch;
                    let text = &segs.buf[start..end];
                    match &mut run {
                        Some((of, t)) if *of == item => {
                            t.text.push_str(text);
                            t.rect.width += w;
                        }
                        other => {
                            if let Some((_, t)) = other.take() {
                                items.push(FragItem::Text(t));
                            }
                            if let InlineItem::Text { style, node, decoration, .. } = &self.b.inline[item] {
                                let f = &fonts[font];
                                let owner = &self.boxes[p.owner];
                                *other = Some((
                                    item,
                                    FragText {
                                        node: *node,
                                        owner: (p.owner != 0).then_some(owner.child),
                                        rect: Rect::new(
                                            pen,
                                            baseline + owner.shift - f.ascent,
                                            w,
                                            f.ascent + f.descent,
                                        ),
                                        text: text.to_string(),
                                        font: f.font.clone(),
                                        color: style.inherited.color,
                                        decoration: *decoration,
                                    },
                                ));
                            }
                        }
                    }
                    pen += w;
                    if stretch > 0.0 || (space && p.split == SPLIT_TAB) {
                        // A justified line keeps one fragment per word, and a tab to a length stop ends its run.
                        if let Some((_, t)) = run.take() {
                            items.push(FragItem::Text(t));
                        }
                    }
                }
                PieceKind::Open(i) => {
                    if let Some((_, t)) = run.take() {
                        items.push(FragItem::Text(t));
                    }
                    pen += self.boxes[i].margin_left;
                    items.push(FragItem::InlineBox { child: self.boxes[i].child, rect: Rect::ZERO });
                    stack.push((i, items.len() - 1, pen));
                    pen += self.boxes[i].left;
                    self.open.push(i);
                }
                PieceKind::Close(i) => {
                    if let Some((_, t)) = run.take() {
                        items.push(FragItem::Text(t));
                    }
                    pen += self.boxes[i].right;
                    if let Some(top) = stack.pop() {
                        self.close_fragment(top, pen, baseline, &mut items);
                    }
                    pen += self.boxes[i].margin_right;
                    self.open.pop();
                }
                PieceKind::Atomic { child, above, height, edge, .. } => {
                    if let Some((_, t)) = run.take() {
                        items.push(FragItem::Text(t));
                    }
                    let top = match edge {
                        Edge::Top => self.y,
                        Edge::Bottom => self.y + line_height - height,
                        Edge::None => baseline + self.boxes[p.owner].shift - above,
                    };
                    let f = &mut self.inner.children[child];
                    f.pos = Point::new(pen + f.margin.left, top + f.margin.top);
                    items.push(FragItem::Atomic { child });
                    pen += p.width;
                }
            }
        }
        if let Some((_, t)) = run.take() {
            items.push(FragItem::Text(t));
        }
        while let Some(top) = stack.pop() {
            self.close_fragment(top, pen, baseline, &mut items);
        }

        let ellipsis_x = (self.ellipsize_overflow && pen > self.left + self.avail + EPS)
            .then(|| ellipsize(ctx, &mut items, baseline, (self.left, self.avail), &self.segs.fonts[0], self.b.style.inherited.color, &self.inner.children));
        for (index, slot) in self.closed.drain(..) {
            if let Some(FragItem::InlineBox { rect, .. }) = items.get_mut(slot) {
                if let Some(x) = ellipsis_x {
                    rect.width = (rect.right().min(x) - rect.x).max(0.0);
                }
                let ib = &mut self.boxes[index];
                ib.rect = Some(union(ib.rect, *rect));
            }
        }
        self.inner.lines.push(FragLine {
            rect: Rect::new(self.left, self.y, self.avail.max(pen - self.left), line_height),
            baseline,
            items,
        });
        if self.inner.first_baseline.is_none() {
            self.inner.first_baseline = Some(baseline);
        }
        self.inner.last_baseline = Some(baseline);
        self.y += line_height;
        self.first_line = false;
        self.width = 0.0;
        self.sync_band(0.0);
    }
}

/// Cuts the items of a line so that an ellipsis in the container's `font` ends within `avail`
/// from `left`, and appends it: `text-overflow: ellipsis` and the last line of a line clamp.
pub(crate) fn ellipsize(ctx: &mut Ctx, items: &mut Vec<FragItem>, baseline: f32, (left, avail): (f32, f32),
    font: &FontInfo, color: makepad_web_types::Color, children: &[Frag<'_>]) -> f32 {
    ellipsize_with(ctx, items, baseline, (left, avail), font, color, children, "\u{2026}")
}

/// [`ellipsize`] with the text that ends the line (`block-ellipsis`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn ellipsize_with(ctx: &mut Ctx, items: &mut Vec<FragItem>, baseline: f32, (left, avail): (f32, f32),
    font: &FontInfo, color: makepad_web_types::Color, children: &[Frag<'_>], ellipsis: &str) -> f32 {
    let width = ctx.measurer.measure_width(&font.font, ellipsis);
    let limit = (left + avail - width).max(left);
    let mut x = left;
    let mut keep = items.len();
    for (i, item) in items.iter_mut().enumerate() {
        let right = match item {
            FragItem::Text(t) if t.rect.right() > limit => {
                if t.rect.x < limit {
                    trim_text(ctx, t, limit - t.rect.x);
                    if !t.text.is_empty() {
                        x = x.max(t.rect.right());
                        keep = i + 1;
                        break;
                    }
                }
                keep = i;
                break;
            }
            FragItem::Text(t) => t.rect.right(),
            FragItem::Atomic { child } => {
                let f = &children[*child];
                let right = f.pos.x + f.size.width;
                if right > limit {
                    keep = i;
                    break;
                }
                right
            }
            FragItem::InlineBox { rect, .. } => {
                if rect.x >= limit {
                    keep = i;
                    break;
                }
                // Its item precedes its contents, which may partly fit.
                if rect.right() > limit {
                    continue;
                }
                rect.right()
            }
        };
        x = x.max(right);
    }
    items.truncate(keep);
    items.push(FragItem::Text(FragText {
        node: None,
        owner: None,
        rect: Rect::new(x, baseline - font.ascent, width, font.ascent + font.descent),
        text: ellipsis.into(),
        font: font.font.clone(),
        color,
        decoration: Default::default(),
    }));
    x
}


/// Lays out the inline content of a block container `content_w` wide.
/// A block that asks for `text-wrap: balance` is laid out again at the
/// narrowest wrap width that keeps its line count.
pub(crate) fn layout_inline<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    definite_h: Option<f32>,
    floats: &mut FloatContext,
    origin: Point,
) -> Inner<'a> {
    let inner = lay(ctx, b, content_w, definite_h, floats, origin, f32::INFINITY);
    let count = inner.lines.len();
    if !crate::ifc_balance::applies(b, floats, count) {
        return inner;
    }
    let wrap = crate::ifc_balance::narrowest(content_w, |w| lay(ctx, b, content_w, definite_h, floats, origin, w).lines.len() == count);
    if wrap < content_w { lay(ctx, b, content_w, definite_h, floats, origin, wrap) } else { inner }
}

fn lay<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    definite_h: Option<f32>,
    floats: &mut FloatContext,
    origin: Point,
    wrap: f32,
) -> Inner<'a> {
    let segs = segments(ctx, b);
    let inh = &b.style.inherited;
    let ltr = inh.direction == Direction::Ltr;
    let align = match inh.text_align {
        TextAlign::Left => Align::Left,
        TextAlign::Right => Align::Right,
        TextAlign::Center => Align::Center,
        TextAlign::Justify => Align::Justify,
        TextAlign::Start if ltr => Align::Left,
        TextAlign::End if !ltr => Align::Left,
        TextAlign::Start | TextAlign::End => Align::Right,
    };
    let indent = inh.text_indent.resolve(content_w);
    let mut st = Lines {
        b,
        segs: &segs,
        avail: content_w,
        wrap,
        left: 0.0, full_width: content_w, floats, origin,
        align,
        ellipsize_overflow: b.style.box_style.text_overflow == TextOverflow::Ellipsis
            && b.style.box_style.overflow_x != Overflow::Visible,
        indent,
        inner: Inner::empty(),
        boxes: vec![InlineBox {
            child: usize::MAX,
            font: 0,
            shift: 0.0,
            margin_left: 0.0,
            margin_right: 0.0,
            left: 0.0,
            right: 0.0,
            top: 0.0,
            bottom: 0.0,
            rect: None,
        }],
        open: Vec::new(),
        closed: Vec::new(),
        pieces: Vec::new(),
        width: indent,
        has_content: false,
        first_line: true,
        y: 0.0,
    };
    st.sync_band(0.0);
    // The inline boxes open at the segment being read.
    let mut scan: Vec<usize> = vec![0];
    let mut chunk = Chunk::default();
    for seg in &segs.segs {
        let owner = scan[scan.len() - 1];
        let (kind, width, piece_owner) = match (seg.kind, &b.inline[seg.item]) {
            (SegKind::Break, _) => {
                st.commit(ctx, &mut chunk);
                st.finish_line(ctx, LineEnd::Forced);
                continue;
            }
            (SegKind::Float, InlineItem::Float(child)) => {
                st.commit(ctx, &mut chunk);
                let font = &segs.fonts[0];
                let f = place_inline_float(ctx, child, st.floats, origin, content_w, definite_h,
                                           st.y, st.width, font.above + font.below);
                st.inner.children.push(f);
                st.sync_band(0.0);
                continue;
            }
            (SegKind::OutOfFlow, InlineItem::OutOfFlow(child)) => {
                let static_pos = Point::new(st.left + st.width + chunk.width, st.y);
                st.inner.abs.push(AbsPending { b: child, static_pos, stacking_parent_order: None });
                continue;
            }
            (SegKind::Word | SegKind::Space, _) => (
                PieceKind::Text {
                    item: seg.item,
                    start: seg.start,
                    end: seg.end,
                    font: seg.font,
                    space: seg.kind == SegKind::Space,
                    collapsible: !seg.preserved,
                },
                seg.width,
                owner,
            ),
            (SegKind::Open, InlineItem::Open { style, node, order }) => {
                let e = box_edges(style, content_w);
                let parent = &segs.fonts[st.boxes[owner].font];
                let own = &segs.fonts[seg.font];
                let em = parent.font.size_px;
                let delta = match style.box_style.vertical_align {
                    VerticalAlign::Baseline | VerticalAlign::Top | VerticalAlign::Bottom => 0.0,
                    VerticalAlign::Sub => em * 0.2,
                    VerticalAlign::Super => -em * 0.4,
                    VerticalAlign::Length(v) => -v,
                    VerticalAlign::Middle => (own.ascent - own.descent) / 2.0 - em * 0.25,
                    VerticalAlign::TextTop => own.ascent - parent.ascent,
                    VerticalAlign::TextBottom => parent.descent - own.descent,
                };
                let mut frag = Frag::bare(*node, *order, style.clone());
                frag.content = PaintContent::Inline;
                frag.margin = e.margin;
                frag.border = e.border;
                frag.padding = e.padding;
                st.inner.children.push(frag);
                st.boxes.push(InlineBox {
                    child: st.inner.children.len() - 1,
                    font: seg.font,
                    shift: st.boxes[owner].shift + delta,
                    margin_left: e.margin.left,
                    margin_right: e.margin.right,
                    left: e.border.left + e.padding.left,
                    right: e.border.right + e.padding.right,
                    top: e.border.top + e.padding.top,
                    bottom: e.border.bottom + e.padding.bottom,
                    rect: None,
                });
                let index = st.boxes.len() - 1;
                scan.push(index);
                (PieceKind::Open(index), e.margin.left + e.border.left + e.padding.left, index)
            }
            (SegKind::Close, _) => {
                if scan.len() < 2 {
                    continue;
                }
                scan.pop();
                let ib = &st.boxes[owner];
                (PieceKind::Close(owner), ib.right + ib.margin_right, owner)
            }
            (SegKind::Atomic, InlineItem::Atomic(child)) => {
                let c = Constraint {
                    cb_width: content_w,
                    cb_height: definite_h,
                    width: WidthMode::FitContent,
                    forced_height: None,
                    independent: true,
                };
                let f = layout_box(ctx, child, &c);
                let height = f.size.height + f.margin.vertical();
                let width = f.size.width + f.margin.horizontal();
                // An inline-block sits on its last line's baseline; a
                // replaced, clipped or empty one on its bottom margin edge.
                let own_baseline = match child.kind {
                    BoxKind::Replaced(_) => None,
                    _ if child.style.box_style.clips_overflow() => None,
                    _ => f.last_baseline,
                };
                let (asc, desc) = match own_baseline {
                    Some(v) => (f.margin.top + v, height - f.margin.top - v),
                    None => (height, 0.0),
                };
                let of = &segs.fonts[st.boxes[owner].font];
                let em = of.font.size_px;
                let (above, below, edge) = match child.style.box_style.vertical_align {
                    VerticalAlign::Baseline => (asc, desc, Edge::None),
                    VerticalAlign::Middle => (height / 2.0 + em * 0.25, height / 2.0 - em * 0.25, Edge::None),
                    VerticalAlign::Sub => (asc - em * 0.2, desc + em * 0.2, Edge::None),
                    VerticalAlign::Super => (asc + em * 0.4, desc - em * 0.4, Edge::None),
                    VerticalAlign::Length(v) => (asc + v, desc - v, Edge::None),
                    VerticalAlign::TextTop => (of.ascent, height - of.ascent, Edge::None),
                    VerticalAlign::TextBottom => (height - of.descent, of.descent, Edge::None),
                    VerticalAlign::Top => (height, 0.0, Edge::Top),
                    VerticalAlign::Bottom => (height, 0.0, Edge::Bottom),
                };
                st.inner.children.push(f);
                let child = st.inner.children.len() - 1;
                (PieceKind::Atomic { child, above, below, height, edge }, width, owner)
            }
            _ => continue,
        };
        if seg.break_before {
            st.commit(ctx, &mut chunk);
        }
        let hyphen_end = seg.hyphen_end;
        chunk.push(Piece { kind, width, owner: piece_owner, split: seg.split, dropped: false, hyphen_end }, &b.inline[seg.item]);
        if seg.break_after {
            st.commit(ctx, &mut chunk);
        }
    }
    st.commit(ctx, &mut chunk);
    st.finish_line(ctx, LineEnd::Last);

    let Lines { mut inner, boxes, y, .. } = st;
    for ib in &boxes[1..] {
        let rect = ib.rect.unwrap_or(Rect::new(0.0, y, 0.0, 0.0));
        let frag = &mut inner.children[ib.child];
        frag.pos = Point::new(rect.x, rect.y);
        frag.size = Size::new(rect.width, rect.height);
    }
    inner.height = y;
    inner.collapse_through = inner.lines.is_empty();
    inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId, LineItem};
    use makepad_web_css::{ComputedStyle, Display, LengthOrAuto};
    use makepad_web_types::{Color, FixedTextMeasurer};
    use std::sync::Arc;

    #[test]
    fn ellipsis_fits_text_and_inline_fragments_in_the_container_font() {
        let layout = |width, overflow, text_overflow| {
            let mut style = ComputedStyle::default();
            style.box_style.display = Display::Block;
            style.box_style.overflow_x = overflow;
            style.box_style.text_overflow = text_overflow;
            let inh = Arc::make_mut(&mut style.inherited);
            inh.white_space = WhiteSpace::NoWrap;
            inh.font_size = 10.0;
            inh.color = Color::WHITE;
            let mut span = ComputedStyle::default();
            let inh = Arc::make_mut(&mut span.inherited);
            inh.font_size = 20.0;
            inh.white_space = WhiteSpace::NoWrap;
            let span = LayoutInputNode::element(2, "span", span, vec![LayoutInputNode::text(3, "é猫🦀Z")]);
            let root = LayoutInputNode::element(1, "div", style, vec![span]);
            compute_layout(&root, Size::new(width, 100.0), &mut FixedTextMeasurer)
        };
        for overflow in [Overflow::Clip, Overflow::Hidden, Overflow::Auto, Overflow::Scroll] {
            let tree = layout(43.0, overflow, TextOverflow::Ellipsis);
            let [LineItem::InlineBox { rect, .. }, LineItem::Text(text), LineItem::Text(mark)] =
                tree.nodes[0].lines[0].items.as_slice() else { panic!("expected a span, a prefix and an ellipsis") };
            assert_eq!(text.text, "é猫🦀");
            assert_eq!(text.rect.right(), 36.0);
            assert_eq!(rect.right(), text.rect.right());
            assert_eq!(tree.border_box(LayoutNodeId(2)), Some(*rect));
            assert_eq!((mark.text.as_str(), mark.rect.x, mark.rect.width), ("…", 36.0, 6.0));
            assert_eq!((mark.font.size_px, mark.color, mark.owner), (10.0, Color::WHITE, 0));
            assert_eq!(tree.nodes[0].scroll_size().width, 48.0, "ellipsizing preserves layout overflow");
        }
        let narrow = layout(3.0, Overflow::Hidden, TextOverflow::Ellipsis);
        assert!(matches!(narrow.nodes[0].lines[0].items.as_slice(), [LineItem::Text(t)] if t.text == "…" && t.rect.x == 0.0));
        for (width, overflow, text_overflow) in [
            (43.0, Overflow::Visible, TextOverflow::Ellipsis),
            (43.0, Overflow::Hidden, TextOverflow::Clip),
            (48.0, Overflow::Hidden, TextOverflow::Ellipsis),
        ] {
            let tree = layout(width, overflow, text_overflow);
            assert!(matches!(tree.nodes[0].lines[0].items.as_slice(),
                [LineItem::InlineBox { .. }, LineItem::Text(t)] if t.text == "é猫🦀Z"));
        }
    }

    #[test]
    fn ellipsis_replaces_a_straddling_atomic_inline_and_the_rest_of_its_line() {
        let mut style = ComputedStyle::default();
        style.box_style.overflow_x = Overflow::Hidden;
        style.box_style.text_overflow = TextOverflow::Ellipsis;
        Arc::make_mut(&mut style.inherited).white_space = WhiteSpace::NoWrap;
        let mut atomic = ComputedStyle::default();
        atomic.box_style.display = Display::InlineBlock;
        atomic.box_style.width = LengthOrAuto::px(30.0);
        let root = LayoutInputNode::element(1, "div", style, vec![
            LayoutInputNode::text(2, "a"),
            LayoutInputNode::element(3, "span", atomic, vec![]),
            LayoutInputNode::text(4, "b"),
        ]);
        let tree = compute_layout(&root, Size::new(25.0, 100.0), &mut FixedTextMeasurer);
        assert!(matches!(tree.nodes[0].lines[0].items.as_slice(), [LineItem::Text(a), LineItem::Text(e)]
            if a.text == "a" && e.text == "…" && e.rect.x == a.rect.right()));
    }
}
