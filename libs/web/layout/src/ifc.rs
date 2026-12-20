#![forbid(unsafe_code)]
//! Inline layout: white-space collapsing, greedy line breaking measured
//! through the caller's `TextMeasurer`, vertical alignment inside the line
//! and `text-align`.
//!
//! The inline items of a block are first cut into measured segments (cached
//! on the box, as they do not depend on the available width), then placed
//! into lines chunk by chunk, a chunk being what lies between two break
//! opportunities.

use crate::bfc::{FloatContext, box_edges, layout_box, Constraint, Ctx, Inner, WidthMode};
use crate::box_tree::{BoxKind, BoxNode, InlineItem};
use crate::ifc_wrap::Chunk;
use crate::paintable::{AbsPending, Frag, PaintContent};
use makepad_web_css::{ComputedStyle, Direction};
use makepad_web_types::{Point, Rect, Size};
use crate::inline_segs::*;
pub(crate) use crate::inline_segs::Segs;

#[cfg(test)]
#[path = "b2b_tests.rs"]
mod b2b_tests;

#[path = "first_line.rs"]
pub(crate) mod first_line;
#[path = "inline_align.rs"]
pub(crate) mod inline_align;

#[path = "text_fit.rs"]
mod text_fit;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    None,
    Top,
    Bottom,
}

#[derive(Clone, Copy)]
pub(crate) enum PieceKind {
    Text { item: usize, start: usize, end: usize, font: usize, space: bool, collapsible: bool, hang_uncond: bool, hang_cond: bool },
    Open(usize),
    Close(usize),
    /// `above` and `below` are the extents of the margin box around the
    /// baseline of the owning inline box.
    Atomic { child: usize, above: f32, below: f32, height: f32, edge: Edge },
    /// Out-of-flow box anchored at this inline position (index into `Lines::oof`).
    OutOfFlow(usize),
}

#[derive(Clone, Copy)]
pub(crate) struct Piece {
    pub(crate) seg_idx: usize,
    pub(crate) kind: PieceKind,
    pub(crate) width: f32,
    /// The inline box the piece sits in (index into `Lines::boxes`).
    pub(crate) owner: usize,
    pub(crate) split: u8,
    pub(crate) dropped: bool,
    pub(crate) hung: bool,
    pub(crate) trimmed: bool,
    pub(crate) drop_at_line_end: bool,
    pub(crate) autospace_before: f32,
    /// Tab stop distance when `split == SPLIT_TAB`.
    pub(crate) tab_stop: f32,
    /// See `Seg::hyphen_end`.
    pub(crate) hyphen_start: usize,
    pub(crate) hyphen_end: usize,
    /// See `Seg::ov_break_depth`.
    pub(crate) ov_break_depth: u8,
    /// See `Seg::after_zwsp`.
    pub(crate) after_zwsp: bool,
    /// Paragraph-resolved UAX #9 embedding level for non-text/marker pieces.
    pub(crate) bidi_level: u8,
}

/// An inline box (`boxes[0]` stands for the block container itself).
pub(crate) struct InlineBox {
    /// Index of its fragment in the container's children.
    pub(crate) child: usize,
    /// Index of its parent `InlineBox` (`0` for top-level inline boxes).
    pub(crate) parent: usize,
    pub(crate) font: usize,
    /// How far its baseline lies below its alignment subtree root's baseline.
    pub(crate) shift: f32,
    /// Line-edge alignment (`Top`/`Bottom`) for this box itself.
    pub(crate) edge: Edge,
    /// Alignment subtree root (`0` for normal baseline-aligned boxes, otherwise the
    /// index of the nearest `Top`/`Bottom` inline box ancestor, or self).
    pub(crate) subtree: usize,
    pub(crate) margin_left: f32,
    pub(crate) margin_right: f32,
    /// Border plus padding on each side.
    pub(crate) left: f32,
    pub(crate) right: f32,
    pub(crate) top: f32,
    pub(crate) bottom: f32,
    pub(crate) ltr: bool,
    /// Set when the box's single closing edge reaches the line being emitted.
    pub(crate) closed: bool,
    /// The union of its fragments so far.
    pub(crate) rect: Option<Rect>,
    /// Rightmost x excluding hung trailing spaces (for parent scrollable overflow).
    pub(crate) scroll_max_right: Option<f32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineEnd {
    Wrap,
    Forced,
    Last,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Align {
    Left,
    Right,
    Center,
    Justify,
}

pub(crate) struct Lines<'a, 's> {
    pub(crate) b: &'a BoxNode<'a>,
    pub(crate) segs: &'s Segs,
    pub(crate) bidi: Option<&'s crate::bidi::BidiData>,
    pub(crate) avail: f32,
    pub(crate) span_index: usize,
    pub(crate) next_span: Option<usize>,
    pub(crate) span_height: f32,
    /// The width lines wrap at when it is less than `avail`, which they
    /// are aligned in (`text-wrap: balance`).
    pub(crate) wrap: f32,
    /// Optional per-forced-break-segment wrap widths for `text-wrap: balance`.
    pub(crate) para_wraps: &'s [f32],
    pub(crate) para_idx: usize,
    pub(crate) bidi_para_idx: usize,
    pub(crate) para_lines: Vec<usize>,
    pub(crate) floats: &'s mut FloatContext,
    pub(crate) origin: Point,
    pub(crate) full_width: f32,
    pub(crate) definite_h: Option<f32>,
    pub(crate) left: f32,
    pub(crate) align: Align,
    pub(crate) group: Option<(f32, f32)>,
    pub(crate) alignments: (Align, Align),
    pub(crate) has_hanging: bool,
    pub(crate) max_letter_spacing: f32,
    pub(crate) hyphenate_limit_lines: Option<u32>,
    pub(crate) consecutive_hyphens: u32,
    pub(crate) left_hang: f32,
    pub(crate) right_hang: f32,
    pub(crate) ltr: bool,
    pub(crate) ellipsize_overflow: bool,
    pub(crate) indent: f32,
    pub(crate) indent_hanging: bool,
    pub(crate) indent_each_line: bool,
    pub(crate) line_indented: bool,
    pub(crate) inner: Inner<'a>,
    pub(crate) boxes: Vec<InlineBox>,
    /// Deferred out-of-flow nodes referenced by `PieceKind::OutOfFlow`.
    pub(crate) oof: Vec<&'a BoxNode<'a>>,
    /// Inline box and item slot for each fragment closed on this line.
    pub(crate) closed: Vec<(usize, usize)>,
    /// The inline boxes open where the current line starts, outermost first.
    pub(crate) open: Vec<usize>,
    pub(crate) pieces: Vec<Piece>,
    /// The previous line's piece buffer, cleared: `finish_line` swaps it with `pieces` so
    /// both keep their heap capacity across every line of the IFC.
    pub(crate) scratch_pieces: Vec<Piece>,
    /// Per-line extents of top/bottom-aligned inline subtrees, cleared per line.
    pub(crate) sub_bounds: Vec<(usize, f32, f32)>,
    /// True once an inline box with `vertical-align: top|bottom` opened (CSS 2.1 §10.8.1).
    pub(crate) has_inline_subtrees: bool,
    /// Ink edge below the previous line when its ruby uses the next line's leading.
    pub(crate) ruby_under_edge: Option<f32>,
    pub(crate) width: f32,
    pub(crate) has_content: bool,
    pub(crate) atomic_height: f32,
    pub(crate) first_line: bool,
    /// Fragment and temporary first-line wrap adjustment of an initial letter.
    pub(crate) initial_letter: Option<(usize, f32)>,
    pub(crate) first_style: Option<&'s first_line::Styles>,
    pub(crate) first_break: Option<&'s std::cell::Cell<Option<first_line::Break>>>,
    pub(crate) line_float_count: usize,
    pub(crate) y: f32,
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
    let want_balance = !ctx.clamp.defer_balance && b.style.inherited.text_wrap == makepad_web_css::TextWrap::Balance;
    let saved_floats = want_balance.then(|| floats.clone());
    let (inner, para_lines) = lay_paras(ctx, b, content_w, definite_h, floats, origin, f32::INFINITY, &[]);
    if !want_balance {
        return inner;
    }
    let init_floats = saved_floats.unwrap();
    if let Some(balanced) = crate::ifc_balance::balance_inline(
        ctx, b, content_w, definite_h, floats, &init_floats, origin, &inner, &para_lines,
    ) {
        balanced
    } else {
        inner
    }
}

pub(crate) fn layout_inline_at_wrap<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    definite_h: Option<f32>,
    floats: &mut FloatContext,
    origin: Point,
    wrap: f32,
) -> Inner<'a> {
    lay_paras(ctx, b, content_w, definite_h, floats, origin, wrap, &[]).0
}

pub(crate) fn layout_inline_at_para_wraps<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    definite_h: Option<f32>,
    floats: &mut FloatContext,
    origin: Point,
    para_wraps: &[f32],
) -> (Inner<'a>, Vec<usize>) {
    lay_paras(ctx, b, content_w, definite_h, floats, origin, f32::INFINITY, para_wraps)
}

fn lay_paras<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    definite_h: Option<f32>,
    floats: &mut FloatContext,
    origin: Point,
    wrap: f32,
    para_wraps: &[f32],
) -> (Inner<'a>, Vec<usize>) {
    let placement = b.style.box_style.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::TextGroupAlign));
    let rtl = b.style.inherited.direction == Direction::Rtl;
    let factor = match placement {
        Some("center") => 0.5,
        Some("left") => 0.0,
        Some("right") => 1.0,
        Some("start") => if rtl { 1.0 } else { 0.0 },
        Some("end") => if rtl { 0.0 } else { 1.0 },
        _ => return lay_lines(ctx, b, content_w, definite_h, floats, origin, wrap, para_wraps, None),
    };
    // Wrapping uses the original containing block. Only alignment uses the
    // widest completed line. Keep float placements from the final layout.
    let mut trial_floats = floats.clone();
    let (trial, _) = lay_lines(ctx, b, content_w, definite_h, &mut trial_floats, origin, wrap, para_wraps, None);
    let extent = trial.lines.iter().map(|line| crate::ifc_balance::line_span_width(line, &trial.children))
        .fold(0.0, f32::max);
    lay_lines(ctx, b, content_w, definite_h, floats, origin, wrap, para_wraps, Some((extent, factor)))
}

fn lay_lines<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    definite_h: Option<f32>,
    floats: &mut FloatContext,
    origin: Point,
    wrap: f32,
    para_wraps: &[f32],
    group: Option<(f32, f32)>,
) -> (Inner<'a>, Vec<usize>) {
    let Some(pseudo) = first_line::effective_first_line_style(b) else {
        let mut segs = segments(ctx, b);
        // The cached build resolved percentage box edges at zero for intrinsic sizing.
        // Where one decided a cursive join, the final width rebuilds at the used basis.
        if segs.joining.basis_dependent && content_w > 0.0 {
            segs = std::rc::Rc::new(build_segments(ctx, b, None, None, content_w));
        }
        return lay_segments(ctx, b, content_w, definite_h, floats, origin, wrap, para_wraps, group, &segs, None, None);
    };
    let styles = first_line::Styles::new(b, pseudo);
    let styled = build_segments(ctx, b, Some(&styles), None, content_w);
    let split = std::cell::Cell::new(None);
    let mut trial_floats = floats.clone();
    let trial = lay_segments(ctx, b, content_w, definite_h, &mut trial_floats, origin, wrap,
        para_wraps, group, &styled, Some(&styles), Some(&split));
    let Some(cut) = split.get() else {
        *floats = trial_floats;
        return trial;
    };
    let mut mixed = build_segments(ctx, b, Some(&styles), Some(first_line::source_cut(&styled, cut)), content_w);
    mixed.first_line_hyphenated = cut.hyphenated;
    lay_segments(ctx, b, content_w, definite_h, floats, origin, wrap, para_wraps, group, &mixed, Some(&styles), None)
}

fn lay_segments<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    definite_h: Option<f32>,
    floats: &mut FloatContext,
    origin: Point,
    wrap: f32,
    para_wraps: &[f32],
    group: Option<(f32, f32)>,
    segs: &Segs,
    first_style: Option<&first_line::Styles>,
    first_break: Option<&std::cell::Cell<Option<first_line::Break>>>,
) -> (Inner<'a>, Vec<usize>) {
    let inh = &b.style.inherited;
    let ltr = inh.direction == Direction::Ltr;
    let bidi_data = crate::text_hang::resolve_bidi(segs, b);
    let ltr = bidi_data.as_ref().map_or(ltr, |data| data.para_levels[0] == 0);
    let alignments = crate::text_hang::line_alignments(&b.style, ltr);
    let indent_flags = inh.ext.as_deref().map_or(0, |e| e.text_indent_flags);
    let indent_hanging = indent_flags & 1 != 0;
    let indent_each_line = indent_flags & 2 != 0;
    let indent = inh.text_indent.resolve(content_w);
    let first_indented = b.first_formatted_line ^ indent_hanging;
    let init_floats = floats.shelves.len();
    let mut st = Lines {
        b,
        segs,
        bidi: bidi_data.as_ref(),
        avail: content_w,
        span_index: 0, next_span: None, span_height: 0.,
        wrap,
        para_wraps,
        para_idx: 0, bidi_para_idx: 0,
        para_lines: vec![0],
        left: 0.0, full_width: content_w, definite_h, floats, origin,
        align: alignments.0, alignments, group, left_hang: 0.0, right_hang: 0.0,
        hyphenate_limit_lines: crate::text_hang::hyphenate_limit_lines(&b.style),
        consecutive_hyphens: 0,
        has_hanging: segs.fonts.iter().any(|f| f.hang.active()),
        max_letter_spacing: segs.fonts.iter().map(|f| f.font.letter_spacing.abs()).fold(0.0, f32::max),
        ltr,
        ellipsize_overflow: b.anon_ellipsize
            || crate::line_ellipsis::clips_inline_axis(&b.style),
        indent,
        indent_hanging,
        indent_each_line,
        line_indented: first_indented,
        inner: Inner::empty(),
        boxes: vec![InlineBox {
            child: usize::MAX,
            parent: 0,
            font: 0,
            shift: 0.0,
            edge: Edge::None,
            subtree: 0,
            margin_left: 0.0,
            margin_right: 0.0,
            left: 0.0,
            right: 0.0,
            top: 0.0,
            bottom: 0.0,
            ltr,
            closed: false,
            rect: None,
            scroll_max_right: None,
        }],
        oof: Vec::new(),
        open: Vec::new(),
        closed: Vec::new(),
        pieces: Vec::new(),
        scratch_pieces: Vec::new(),
        sub_bounds: Vec::new(),
        has_inline_subtrees: false,
        ruby_under_edge: None,
        width: if first_indented { indent } else { 0.0 },
        has_content: false,
        atomic_height: 0.0,
        first_line: true, initial_letter: None, first_style, first_break,
        line_float_count: init_floats,
        y: 0.0,
    };
    st.sync_band(0.0);
    // The inline boxes open at the segment being read.
    let mut scan: Vec<usize> = vec![0];
    let mut chunk = Chunk::default();
    let mut pending_commit = false;
    let mut switched_first_line = false;
    for (seg_idx, seg) in segs.segs.iter().enumerate() {
        if first_break.is_some_and(|split| split.get().is_some()) { break; }
        if !switched_first_line && seg.after_first_line {
            switched_first_line = true;
            let fonts = segs.first_line_fonts.as_deref().expect("normal fonts for first-line continuation");
            st.commit(ctx, &mut chunk);
            if st.first_line { st.finish_first_line_prefix(ctx); }
            for &owner in &scan {
                if let Some(&(_, normal)) = fonts.iter().find(|&&(styled, _)| styled == st.boxes[owner].font) {
                    st.boxes[owner].font = normal;
                }
            }
            pending_commit = false;
            st.sync_band(0.0);
        }
        if seg.kind == SegKind::Bidi {
            continue;
        }
        if pending_commit && seg.kind != SegKind::Close {
            st.commit(ctx, &mut chunk);
            pending_commit = false;
        }
        let owner = scan[scan.len() - 1];
        let (kind, width, piece_owner) = match (seg.kind, &b.inline[seg.item]) {
            (SegKind::Break, item) => {
                st.commit_at_end(ctx, &mut chunk, LineEnd::Forced);
                st.finish_line(ctx, LineEnd::Forced);
                if let InlineItem::Break(clr) = *item {
                    if clr != makepad_web_css::Clear::None {
                        let cy = st.floats.clear_y(clr);
                        if cy.is_finite() {
                            st.y = st.y.max(cy - st.origin.y);
                            st.sync_band(0.0);
                        }
                    }
                }
                st.para_idx += 1;
                st.para_lines.push(0);
                if let Some(data) = &bidi_data {
                    st.bidi_para_idx += usize::from(!seg.continues_bidi_paragraph);
                    st.ltr = data.para_levels[st.bidi_para_idx] == 0;
                    st.alignments = crate::text_hang::line_alignments(&b.style, st.ltr);
                }
                continue;
            }
            (SegKind::Float, InlineItem::Float(child)) => {
                let next_no_break = segs.segs[seg_idx + 1..]
                    .iter()
                    .find(|s| !matches!(s.kind, SegKind::Open | SegKind::Close | SegKind::Float | SegKind::OutOfFlow | SegKind::Bidi))
                    .is_some_and(|s| matches!(s.kind, SegKind::Word | SegKind::Atomic) && !s.break_before);
                if chunk.has_inline_content() && next_no_break {
                    chunk.floats.push((child, owner));
                } else {
                    st.commit(ctx, &mut chunk);
                    st.place_inline_float_now(ctx, child, owner);
                }
                continue;
            }
            (SegKind::OutOfFlow, InlineItem::OutOfFlow(child)) => {
                let next_inline = !seg.break_after
                    && segs.segs[seg_idx + 1..]
                        .iter()
                        .find(|s| !matches!(s.kind, SegKind::Open | SegKind::Close | SegKind::OutOfFlow | SegKind::Bidi))
                        .is_some_and(|s| matches!(s.kind, SegKind::Word | SegKind::Atomic) && !s.break_before);
                if st.has_content || chunk.has_inline_content() || next_inline {
                    let oof = st.oof.len();
                    st.oof.push(child);
                    (PieceKind::OutOfFlow(oof), 0.0, owner)
                } else {
                    let w = if st.has_content || child.static_inline { st.width } else { 0.0 };
                    let x = if st.ltr {
                        st.left + w + chunk.width
                    } else {
                        st.left + st.avail - w - chunk.width
                    };
                    let mut p = AbsPending::new(child, Point::new(x, st.y));
                    p.rtl_static = !st.ltr;
                    p.inline_owner = (owner > 0).then(|| st.boxes[owner].child);
                    p.stacking_parent_order = st.inline_stacking_parent(owner);
                    st.inner.abs.push(p);
                    continue;
                }
            }
            (SegKind::Word | SegKind::Space, _) => {
                let width = if seg.split == SPLIT_TAB && seg.tab_stop > 0.0 {
                    let half_ch = ctx.measurer.measure_width(&segs.fonts[st.boxes[0].font].font, "0") / 2.0;
                    tab_advance(st.tab_origin() + st.width + chunk.width, seg.tab_stop, half_ch)
                } else {
                    seg.width + seg.intrinsic_hang
                };
                (
                    PieceKind::Text {
                        item: seg.item,
                        start: seg.start,
                        end: seg.end,
                        font: seg.font,
                        space: seg.kind == SegKind::Space,
                        collapsible: !seg.preserved,
                        hang_uncond: seg.hang_uncond,
                        hang_cond: seg.hang_cond,
                    },
                    width,
                    owner,
                )
            }
            (SegKind::Open, InlineItem::Open { style, node, order }) => {
                let e = box_edges(style, content_w);
                let parent = &segs.fonts[st.boxes[owner].font];
                let own = &segs.fonts[seg.font];
                let parent_style: &ComputedStyle = if owner == 0 { &b.style } else { &st.inner.children[st.boxes[owner].child].style };
                let (delta, edge) = inline_align::inline_box_shift(style, parent_style, own, parent);
                let mut frag = Frag::bare(*node, *order, style.clone());
                frag.content = PaintContent::Inline;
                frag.margin = e.margin;
                frag.border = e.border;
                frag.padding = e.padding;
                frag.inline_parent = (owner > 0).then(|| st.boxes[owner].child);
                st.inner.children.push(frag);
                let index = st.boxes.len();
                let (subtree, shift) = if edge != Edge::None {
                    (index, 0.0)
                } else {
                    (st.boxes[owner].subtree, st.boxes[owner].shift + delta)
                };
                st.has_inline_subtrees |= subtree != 0;
                let ib_ltr = style.inherited.direction == Direction::Ltr;
                // The line breaker works along the line; the fragment keeps physical edges.
                let ws = b.style.inherited.writing_space();
                let [margin, border, padding] = [e.margin, e.border, e.padding].map(|s| inline_align::line_sides(ws, s));
                let left_bp = border.left + padding.left;
                let right_bp = border.right + padding.right;
                st.boxes.push(InlineBox {
                    child: st.inner.children.len() - 1,
                    parent: owner,
                    font: seg.font,
                    shift,
                    edge,
                    subtree,
                    margin_left: margin.left,
                    margin_right: margin.right,
                    left: left_bp,
                    right: right_bp,
                    top: border.top + padding.top,
                    bottom: border.bottom + padding.bottom,
                    ltr: ib_ltr,
                    closed: false,
                    rect: None,
                    scroll_max_right: None,
                });
                scan.push(index);
                let start_w = if ib_ltr { margin.left + left_bp } else { margin.right + right_bp };
                (PieceKind::Open(index), start_w, index)
            }
            (SegKind::Close, _) => {
                if scan.len() < 2 {
                    continue;
                }
                scan.pop();
                let ib = &st.boxes[owner];
                let end_w = if ib.ltr { ib.right + ib.margin_right } else { ib.left + ib.margin_left };
                (PieceKind::Close(owner), end_w, owner)
            }
            (SegKind::Atomic, InlineItem::Atomic(child)) => {
                let c = Constraint {
                    cb_width: content_w,
                    cb_height: definite_h,
                    width: WidthMode::FitContent,
                    forced_height: None,
                    independent: true,
                };
                let mut f = if matches!(child.kind, BoxKind::RubyColumn(_)) {
                    crate::ruby::set_tab_origin(child, st.tab_origin() + st.width + chunk.width);
                    let line = first_style.filter(|_| !seg.after_first_line)
                        .map(|fl| (&*b.style, &*fl.pseudo));
                    let mut f = crate::ruby::layout_column(ctx, child, &c, line);
                    let (left, right) = crate::ruby::overhang(ctx, child, segs, seg_idx, f.size.width);
                    f.margin.left = -left;
                    f.margin.right = -right;
                    f
                } else { layout_box(ctx, child, &c) };
                f.inline_parent = (owner > 0).then(|| st.boxes[owner].child);
                let height = f.size.height + f.margin.vertical();
                let width = f.size.width + f.margin.horizontal();
                let own_baseline = inline_align::baseline_source(child)
                    .and_then(|first| if first { f.first_baseline } else { f.last_baseline });
                let asc = match own_baseline {
                    Some(v) => f.margin.top + v,
                    None => height,
                };
                let of = &segs.fonts[st.boxes[owner].font];
                let parent_style: &ComputedStyle = if owner == 0 { &b.style } else { &st.inner.children[st.boxes[owner].child].style };
                let (above, below, edge) = inline_align::atomic_extents(
                    ctx, &child.style, parent_style, of, height, asc, own_baseline.is_some());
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
        chunk.push(Piece {
            seg_idx,
            kind,
            width,
            owner: piece_owner,
            split: seg.split,
            dropped: false,
            hung: false,
            trimmed: seg.trimmed,
            drop_at_line_end: seg.hang_uncond && &segs.buf[seg.start..seg.end] == "\u{1680}",
            autospace_before: seg.autospace_before,
            tab_stop: seg.tab_stop,
            hyphen_start: seg.hyphen_start, hyphen_end,
            ov_break_depth: seg.ov_break_depth,
            after_zwsp: seg.after_zwsp,
            bidi_level: bidi_data.as_ref().map_or(0, |bd| bd.seg_levels[seg_idx]),
        });
        if seg.break_after {
            pending_commit = true;
        }
    }
    st.commit_at_end(ctx, &mut chunk, LineEnd::Last);
    st.finish_line(ctx, LineEnd::Last);

    let Lines { mut inner, boxes, y, para_lines, .. } = st;
    for ib in &boxes[1..] {
        let rect = ib.rect.unwrap_or(Rect::new(0.0, y, 0.0, 0.0));
        let frag = &mut inner.children[ib.child];
        frag.pos = Point::new(rect.x, rect.y);
        frag.size = Size::new(rect.width, rect.height);
        frag.hung_inline_max_right = ib.scroll_max_right;
    }
    inner.height = y;
    if let Some(spec) = text_fit::parse_text_fit(inh) {
        text_fit::apply_text_fit(ctx, b, &mut inner, &para_lines, spec);
    }
    inner.collapse_through = inner.lines.is_empty();
    (inner, para_lines)
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LineItem};
    use makepad_web_css::{style_ext::InheritedExt, BoxStyle, ComputedStyle, Display, PropId, WhiteSpace};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    /// A text run on a line: its text, x from the line start, width and font size.
    type Run = (String, f32, f32, f32);

    /// The lines of a `width` wide root block of 10px text (6px advances, 12px lines)
    /// with `text-fit: fit`: each line's height and text runs.
    fn fit(fit: &str, ws: WhiteSpace, width: f32, text: &str) -> Vec<(f32, Vec<Run>)> {
        let mut s = ComputedStyle { box_style: BoxStyle { display: Display::Block, ..Default::default() }, ..Default::default() };
        let inh = Arc::make_mut(&mut s.inherited);
        (inh.font_size, inh.white_space) = (10.0, ws);
        let mut ext = InheritedExt::default();
        ext.set_extra(PropId::TextFit, Some(fit.into()));
        inh.ext = Some(Arc::new(ext));
        let root = LayoutInputNode::element(1, "div", s, vec![LayoutInputNode::text(2, text)]);
        let tree = compute_layout(&root, Size::new(width, 400.0), &mut FixedTextMeasurer);
        tree.nodes[0].lines.iter().map(|l| (l.rect.height, l.items.iter().filter_map(|i| match i {
            LineItem::Text(t) if !t.text.trim().is_empty() =>
                Some((t.text.clone(), t.rect.x - l.rect.x, t.rect.width, tree.fragment_font(t).size_px)),
            _ => None,
        }).collect())).collect()
    }

    fn sizes(lines: &[(f32, Vec<Run>)]) -> Vec<(f32, Vec<(f32, f32)>)> {
        let round = |v: f32| (v * 1000.0).round() / 1000.0;
        lines.iter().map(|(h, runs)| (round(*h), runs.iter().map(|r| (round(r.2), round(r.3))).collect())).collect()
    }

    #[test]
    fn text_fit_grow_shrink_consistent_and_per_line_skips_blank_lines() {
        // grow consistent: the widest line (60px) sets one factor of 2 for every line; the blank
        // line asks for nothing but its strut scales with the rest.
        let grow = fit("grow", WhiteSpace::Pre, 120.0, "AAAAA\nAAAAAAAAAA\n\nAA");
        assert_eq!(sizes(&grow), [(24.0, vec![(60.0, 20.0)]), (24.0, vec![(120.0, 20.0)]), (24.0, vec![]), (24.0, vec![(24.0, 20.0)])],
            "grow consistent: x2 on every line, blank line included in the restack");
        // shrink consistent: the overflowing 60px line in 30px shrinks every line by 0.5.
        let shrink = fit("shrink", WhiteSpace::Pre, 30.0, "AAAAAAAAAA\nAAAAA");
        assert_eq!(sizes(&shrink), [(6.0, vec![(30.0, 5.0)]), (6.0, vec![(15.0, 5.0)])], "shrink consistent: x0.5");
        // A shrink never grows and a grow never shrinks.
        assert_eq!(sizes(&fit("shrink", WhiteSpace::Pre, 120.0, "AA")), [(12.0, vec![(12.0, 10.0)])], "shrink leaves fitting text");
        assert_eq!(sizes(&fit("grow", WhiteSpace::Pre, 6.0, "AA")), [(12.0, vec![(12.0, 10.0)])], "grow leaves overflowing text");
        // per-line: each wrapped line fills the line box on its own; the last line is not scaled.
        let per_line = fit("grow per-line", WhiteSpace::Normal, 60.0, "AAAAA AAAAAAAA AA");
        assert_eq!(sizes(&per_line), [(24.0, vec![(60.0, 20.0)]), (15.0, vec![(60.0, 12.5)]), (12.0, vec![(12.0, 10.0)])],
            "per-line: x2 and x1.25, last line untouched");
        // per-line-all scales the last line too, bounded by the percentage limit.
        let all = fit("grow per-line-all 300%", WhiteSpace::Pre, 120.0, "AA\nAAAAAAAAAA");
        assert_eq!(sizes(&all), [(36.0, vec![(36.0, 30.0)]), (24.0, vec![(120.0, 20.0)])], "per-line-all: x3 (capped), x2");
        assert_eq!((all[1].1[0].1, all[0].1[0].1), (0.0, 0.0), "start alignment keeps the line start");
        let spec = super::text_fit::parse_text_fit;
        let mut inh = makepad_web_css::InheritedStyle::default();
        assert!(spec(&inh).is_none(), "no text-fit");
        let mut ext = InheritedExt::default();
        ext.set_extra(PropId::TextFit, Some("shrink per-line 75%".into()));
        inh.ext = Some(Arc::new(ext));
        let parsed = spec(&inh).unwrap();
        assert_eq!((parsed.mode, parsed.scope, parsed.limit_scale), (super::text_fit::TextFitMode::Shrink,
            super::text_fit::TextFitScope::PerLine, Some(0.75)));
        assert_eq!((parsed.clamp(0.5), parsed.clamp(0.9), parsed.clamp(3.0)), (0.75, 0.9, 1.0), "shrink: between the limit and 1");
    }
}
