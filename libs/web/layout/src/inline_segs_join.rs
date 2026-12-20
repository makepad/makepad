#![forbid(unsafe_code)]
//! Cursive joining across the measured segments of one block (Unicode 16 §9.2,
//! ArabicShaping): which logical neighbours of a measured byte range join it, and the
//! ordinary Unicode query that tells a shaping measurer so with boundary ZWJs.
//!
//! The plan is built once per segment build, in logical order, before any width is
//! final. Box edges with margin, border or padding, isolates, atomics, hard breaks,
//! spaces and baseline shifts are barriers; colour, font, decoration, soft wraps and
//! unused soft hyphens are not. Text that stands upright in a vertical line joins nothing
//! and measures cluster by cluster, as projection places it. Every width query of a range
//! (words, wrap prefixes, bidi level runs) goes through [`measure_range`], so a cached width
//! keyed by font and query text replays exactly what a fresh measurement returns.

use crate::bfc::{box_edges, Ctx};
use crate::box_tree::{BoxNode, InlineItem};
use crate::inline_segs::{tab_advance, Seg, SegKind, Segs, SPLIT_OVERFLOW, SPLIT_OVERFLOW_MIN, SPLIT_TAB};
use makepad_web_css::{ClipPath, ComputedStyle, Direction, PropId, VerticalAlign, WritingMode};
use makepad_web_types::{FontSpec, TextMeasurer};
use std::borrow::Cow;
use std::cell::RefCell;
use std::ops::Range;

#[path = "inline_segs_marks.rs"]
mod marks;

const ZWJ: char = '\u{200D}';

/// Unicode joining type. `C` (join causing) is kept apart from `D`: tatweel and ZWJ.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum JoiningType { U, R, D, C, T }

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct JoinEdges {
    /// The logical predecessor joins this unit.
    pub(crate) before: bool,
    /// This unit joins its logical successor.
    pub(crate) after: bool,
}

/// One joined participant: its scalar and the transparent marks after it.
pub(crate) struct JoiningUnit {
    /// Byte range in `Segs::buf`.
    pub(crate) bytes: Range<usize>,
    pub(crate) edges: JoinEdges,
}

/// A lam and the alef it ligates with, each with its marks: one glyph wherever both sit on
/// one line. Only the plan makes these, for pairs whose letters and marks paint alike and
/// that no hard break or ordinary wrap opportunity separates; its byte offset names it.
pub(crate) struct Ligature {
    /// The lam and its marks, which may come from other text items (`ل<span>َ</span>ا`).
    pub(crate) lam: Range<usize>,
    pub(crate) alef: Range<usize>,
    /// The lam's outside join before, and the alef's after.
    pub(crate) edges: JoinEdges,
    /// Split between segments that always share a line: one query measures the pair and each
    /// base takes half of it (`ع<span>ل</span>ا`). Otherwise the pair is one word, or an
    /// overflow-only opportunity separates it: its pieces keep their own contextual widths
    /// until line breaking puts both on one line (`ifc_wrap`).
    pub(crate) shared: bool,
}

/// The joined participants of a block, sorted by logical byte start. Empty (no
/// allocation) for text without a dual- or join-causing scalar, which covers ASCII.
#[derive(Default)]
pub(crate) struct JoiningPlan {
    pub(crate) units: Vec<JoiningUnit>,
    /// Every lam-alef pair that ligates, sorted by position.
    pub(crate) ligatures: Vec<Ligature>,
    /// Byte ranges of cursive text that stands upright in a vertical line, sorted.
    pub(crate) upright: Vec<Range<usize>>,
    /// A percentage inline edge resolved to zero at the plan's basis; a final layout at a
    /// positive basis rebuilds the segments (`ifc::lay_lines`).
    pub(crate) basis_dependent: bool,
    /// Per font: whether a standalone ZWJ measures zero, i.e. the measurer shapes.
    zwj_free: RefCell<Vec<(FontSpec, bool)>>,
}

fn in_arabic_blocks(u: u32) -> bool {
    matches!(u, 0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF)
}

/// The joining type of `c` (Unicode 17 DerivedJoiningType): the ArabicShaping lists for the
/// Arabic blocks, then the Unicode default, `T` for `Mn`, `Me` and `Cf` (ZWSP, the directional
/// marks, embeddings and overrides and the invisible operators among them) and `U` for the
/// rest. Authored presentation forms are literal glyphs (`U`). Bidi controls still end a join
/// where they start another run: that is the IFC's [`bidi_barrier`], not a joining type.
pub(crate) fn joining_type(c: char) -> JoiningType {
    use JoiningType::*;
    let u = c as u32;
    match u {
        0x0640 => C,
        0x200D => C,
        0x200C => U,
        0x0620 | 0x0626 | 0x0628 | 0x062A..=0x062E | 0x0633..=0x063F | 0x0641..=0x0647
        | 0x0649..=0x064A | 0x066E..=0x066F | 0x0678..=0x0687 | 0x069A..=0x06BF | 0x06C1..=0x06C2
        | 0x06CC | 0x06CE | 0x06D0..=0x06D1 | 0x06FA..=0x06FC | 0x06FF => D,
        0x0622..=0x0625 | 0x0627 | 0x0629 | 0x062F..=0x0632 | 0x0648 | 0x0671..=0x0673
        | 0x0675..=0x0677 | 0x0688..=0x0699 | 0x06C0 | 0x06C3..=0x06CB | 0x06CD | 0x06CF
        | 0x06D2..=0x06D3 | 0x06D5 | 0x06EE..=0x06EF => R,
        0x0610..=0x061A | 0x061C | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4
        | 0x06E7..=0x06E8 | 0x06EA..=0x06ED => T,
        0x0759..=0x075B | 0x076B..=0x076C | 0x0771 | 0x0773..=0x0774 | 0x0778..=0x0779 => R,
        0x0750..=0x077F => D,
        0x08A0..=0x08A9 | 0x08AF..=0x08B0 | 0x08B3..=0x08B8 | 0x08BA..=0x08C8 => D,
        0x08AA..=0x08AC | 0x08AE | 0x08B1..=0x08B2 | 0x08B9 => R,
        0x08CA..=0x08E1 | 0x08E3..=0x08FF => T,
        // Format characters ArabicShaping lists as non-joining: the prepended number and ayah
        // signs, and the directional isolates. ALM (U+061C) and the soft hyphen stay transparent.
        0x0600..=0x0605 | 0x06DD | 0x0890..=0x0891 | 0x08E2 | 0x2066..=0x2069 => U,
        _ if marks::is_mark_or_format(c) => T,
        _ => U,
    }
}

/// Whether joins pass across `c`: joining type `T`.
pub(crate) fn joins_transparently(c: char) -> bool {
    joining_type(c) == JoiningType::T
}

/// True for a scalar a shaping backend must see in logical order: Arabic-script
/// letters, marks and literal forms, and the joining controls. Digits and neutral
/// punctuation stay ordinary visual text.
pub(crate) fn shapes_cursively(c: char) -> bool {
    let u = c as u32;
    let arabic = in_arabic_blocks(u) || matches!(u, 0xFB50..=0xFDFF | 0xFE70..=0xFEFC);
    matches!(c, '\u{200C}' | ZWJ) || (arabic && (crate::bidi::is_strong_rtl(c) || joining_type(c) == JoiningType::T))
}

/// Calls `visit(byte, scalar, joined_before, joined_after)` for every scalar of a
/// standalone logical string, in source order. Transparent scalars report no joins.
pub(crate) fn visit_joins(text: &str, mut visit: impl FnMut(usize, char, bool, bool)) {
    use JoiningType::*;
    let mut forward = false;
    for (i, c) in text.char_indices() {
        let t = joining_type(c);
        if t == T {
            visit(i, c, false, false);
            continue;
        }
        let before = forward && matches!(t, R | D | C);
        forward = matches!(t, D | C);
        let after = forward && text[i + c.len_utf8()..].chars().map(joining_type).find(|&n| n != T)
            .is_some_and(|n| matches!(n, R | D | C));
        visit(i, c, before, after);
    }
}

/// A box edge breaks joining when its own margin, border or padding on that side is
/// nonzero, each tested alone, or when the box isolates, embeds or shifts the baseline.
fn edge_barrier(style: &ComputedStyle, open: bool, basis: f32, dependent: &mut bool) -> bool {
    if crate::bidi::unicode_bidi(style) != "normal" {
        return true;
    }
    if !matches!(style.box_style.misc.vertical_align, VerticalAlign::Baseline)
        && style.box_style.misc.vertical_align != VerticalAlign::Length(0.0)
    {
        return true;
    }
    let left = open == (style.inherited.direction == Direction::Ltr);
    let (m, p) = (&style.box_style.margin, &style.box_style.padding);
    // A percentage edge resolved against no basis yet may change once the basis is known,
    // whether or not it breaks the join now: its expression says so, not two samples of it.
    *dependent |= basis == 0.0 && if left { m.left.has_percent() || p.left.has_percent() } else { m.right.has_percent() || p.right.has_percent() };
    let e = box_edges(style, basis);
    let side = if left { [e.margin.left, e.border.left, e.padding.left] } else { [e.margin.right, e.border.right, e.padding.right] };
    side.iter().any(|v| *v != 0.0)
}

/// Whether text of `style` stands upright in a line of `mode`: `text-orientation: upright` in
/// `vertical-*`. Each of its clusters then stands alone in its own cell.
pub(crate) fn stands_upright(mode: WritingMode, style: &ComputedStyle) -> bool {
    matches!(mode, WritingMode::VerticalRl | WritingMode::VerticalLr)
        && style.inherited.ext.as_ref().and_then(|e| e.extra(PropId::TextOrientation)) == Some("upright")
}

/// Bidi marks (LRM, RLM, ALM) are transparent; embeddings, overrides and isolates
/// start another run.
fn bidi_barrier(seg: &Seg) -> bool {
    !matches!(seg.start, 0x200E | 0x200F | 0x061C)
}

/// A box whose own paint a single glyph drawn by one owner could not honour, so a lam and an
/// alef on either side of its edge stay separate glyphs: compositing, filtering (functions or a
/// `url()`), clipping (`clip-path` or the CSS 2 `clip`), masking or transforming it, positioning
/// it, clipping its background to its text, or painting a background or shadow that paint
/// draws between the two halves' ink.
fn paint_effect(style: &ComputedStyle) -> bool {
    let b = &style.box_style;
    let ext = b.ext.as_deref();
    let clip = b.fx.clip_path != ClipPath::None || b.legacy_clip().is_some()
        || ext.and_then(|e| e.extra(PropId::ClipPath)).is_some_and(|c| c.trim() != "none");
    let filter = !b.fx.filter.is_empty() || ext.is_some_and(|e| e.filter_css.is_some() || e.extra(PropId::Filter).is_some_and(|f| f.trim() != "none"));
    let text_clip = ext.and_then(|e| e.bg_clips_css.as_deref()).is_some_and(|l| l.iter().any(|c| c.contains("text")));
    let backdrop = b.paint.background_color.a > 0 || !b.paint.background_images.is_empty() || !b.paint.box_shadow.is_empty();
    b.fx.opacity < 1.0 || filter || b.mask().is_some() || !b.fx.transform.is_empty() || clip || text_clip || backdrop
        || b.fx.mix_blend_mode != Default::default() || b.position != Default::default() || b.fx.isolation != Default::default()
}

/// Whether the lam unit in segment `from` and the alef in segment `to` ligate, and if so whether
/// the pair shares one measurement (see [`Ligature::shared`]): only marks after the lam (a
/// control is an explicit boundary), no hard break or ordinary wrap opportunity between them, and
/// equal font, colour, visibility, shadow, decoration and fill on the lam, the alef and every
/// mark between them. An overflow-only or hyphenation opportunity between two segments leaves
/// the pair whole to line breaking, which splits it only where it breaks the line there; marks
/// of their own item then keep the pair apart.
fn ligates(segs: &Segs, block: &BoxNode<'_>, lam: &str, from: usize, to: usize) -> Option<bool> {
    let mut chars = lam.chars();
    if chars.next() != Some('\u{0644}') || !chars.all(|c| joining_type(c) == JoiningType::T) {
        return None;
    }
    if from == to {
        return Some(false);
    }
    // A boundary's opportunity may sit on a box edge segment between them.
    let between = &segs.segs[from..=to];
    if between[..between.len() - 1].iter().any(|s| s.break_after) || between[1..].iter().any(|s| s.break_before) {
        return None;
    }
    // A discretionary hyphen is such an opportunity too: the line breaker takes it only where
    // the pair does not fit, and then gives each letter its own advance.
    let overflow = between[..between.len() - 1].iter()
        .any(|s| s.ov_break_depth > 0 || s.overflow_min_break_after || s.hyphen_end > 0);
    let paint = |s: &Seg| seg_paint(segs, block, s);
    let lam_paint = paint(&segs.segs[from])?;
    let mut marks = between[1..between.len() - 1].iter().filter(|s| matches!(s.kind, SegKind::Word | SegKind::Space));
    if overflow && marks.clone().next().is_some() {
        return None;
    }
    let alike = marks.all(|s| paint(s).as_ref() == Some(&lam_paint)) && paint(&segs.segs[to]).as_ref() == Some(&lam_paint);
    alike.then_some(!overflow)
}

/// The paint one glyph drawn for text segment `s` takes from its item: font, colour,
/// visibility, shadow, decoration and fill. `None` for a segment of no text item.
fn seg_paint<'s, 'b: 's>(segs: &'s Segs, block: &'s BoxNode<'b>, s: &Seg) -> Option<impl PartialEq + 's> {
    match &block.inline[s.item] {
        InlineItem::Text { style, decoration, .. } => Some((&segs.fonts[s.font].font, style.inherited.color, style.inherited.visibility,
            style.inherited.text_shadow.clone(), *decoration,
            style.inherited.ext.as_deref().and_then(|e| e.extra(PropId::WebkitTextFillColor)))),
        _ => None,
    }
}

pub(crate) fn plan_joining(segs: &Segs, block: &BoxNode<'_>, inline_basis: f32) -> JoiningPlan {
    use JoiningType::*;
    let mut plan = JoiningPlan::default();
    if segs.buf.is_ascii() {
        return plan;
    }
    let text_segs = || segs.segs.iter().filter(|s| matches!(s.kind, SegKind::Word | SegKind::Space));
    if !text_segs().any(|s| segs.buf[s.start..s.end].chars().any(|c| matches!(joining_type(c), D | C))) {
        return plan;
    }
    // The last participant: its unit, whether it joins forward, and its segment.
    let mut prev: Option<(usize, bool, usize)> = None;
    // No box with its own paint effect opened or closed since the last participant.
    let mut plain = true;
    // Each pair: the lam's unit, where its alef starts, whether it is shared, the lam's segment,
    // and where the alef's own marks end once one of another paint follows.
    let mut pairs: Vec<(Range<usize>, usize, bool, usize, Option<usize>)> = Vec::new();
    let mut open: Vec<&ComputedStyle> = Vec::new();
    let mode = block.style.inherited.writing_mode();
    for (index, seg) in segs.segs.iter().enumerate() {
        match seg.kind {
            SegKind::Word | SegKind::Space => {
                // Upright text joins nothing; its cursive words measure cluster by cluster.
                if let InlineItem::Text { style, .. } = &block.inline[seg.item] {
                    if stands_upright(mode, style) && crate::text_combine::of(style).is_none() {
                        prev = None;
                        let text = &segs.buf[seg.start..seg.end];
                        if seg.kind == SegKind::Word && text.chars().any(|c| matches!(joining_type(c), D | C)) {
                            match plan.upright.last_mut() {
                                Some(r) if r.end == seg.start => r.end = seg.end,
                                _ => plan.upright.push(seg.start..seg.end),
                            }
                        }
                        continue;
                    }
                }
                for (offset, c) in segs.buf[seg.start..seg.end].char_indices() {
                    let at = seg.start + offset;
                    let t = joining_type(c);
                    if t == T {
                        if let Some((unit, ..)) = prev {
                            let u = &mut plan.units[unit];
                            // A mark after the alef joins the ligature glyph only if it paints alike.
                            if let Some(p) = pairs.last_mut().filter(|p| p.1 == u.bytes.start && p.4.is_none()) {
                                if !plain || seg_paint(segs, block, seg) != seg_paint(segs, block, &segs.segs[p.3]) {
                                    p.4 = Some(u.bytes.end);
                                }
                            }
                            u.bytes.end = at + c.len_utf8();
                        }
                        continue;
                    }
                    let joins = matches!(t, R | D | C) && prev.is_some_and(|(_, forward, _)| forward);
                    if let (true, Some((unit, _, from))) = (joins, prev) {
                        plan.units[unit].edges.after = true;
                        let lam = plan.units[unit].bytes.clone();
                        if plain && matches!(c, '\u{0622}' | '\u{0623}' | '\u{0625}' | '\u{0627}') {
                            if let Some(shared) = ligates(segs, block, &segs.buf[lam.clone()], from, index) {
                                pairs.push((lam, at, shared && from != index, from, None));
                            }
                        }
                    }
                    plan.units.push(JoiningUnit { bytes: at..at + c.len_utf8(), edges: JoinEdges { before: joins, after: false } });
                    prev = Some((plan.units.len() - 1, matches!(t, D | C), index));
                    plain = true;
                }
            }
            SegKind::Open => {
                if let InlineItem::Open { style, .. } = &block.inline[seg.item] {
                    open.push(style);
                    if edge_barrier(style, true, inline_basis, &mut plan.basis_dependent) { prev = None; }
                    plain &= !paint_effect(style);
                }
            }
            SegKind::Close => {
                if let Some(style) = open.pop() {
                    if edge_barrier(style, false, inline_basis, &mut plan.basis_dependent) { prev = None; }
                    plain &= !paint_effect(style);
                }
            }
            SegKind::Bidi if !bidi_barrier(seg) => {}
            SegKind::Atomic | SegKind::Break | SegKind::Bidi => prev = None,
            SegKind::Float | SegKind::OutOfFlow => {}
        }
    }
    plan.units.retain(|u| u.edges.before || u.edges.after);
    // The alef's unit (with its marks) is complete only now.
    for (lam, alef_at, shared, _, frozen) in pairs {
        let find = |start: usize| plan.units.binary_search_by_key(&start, |u| u.bytes.start).ok().map(|i| &plan.units[i]);
        if let (Some(l), Some(a)) = (find(lam.start), find(alef_at)) {
            let edges = JoinEdges { before: l.edges.before, after: a.edges.after };
            let alef = a.bytes.start..frozen.unwrap_or(a.bytes.end);
            plan.ligatures.push(Ligature { lam, alef, edges, shared });
        }
    }
    plan
}

impl JoiningPlan {
    /// Whether the logical neighbours outside `bytes` join its first and last participants.
    pub(crate) fn edges(&self, bytes: Range<usize>) -> JoinEdges {
        if self.units.is_empty() || bytes.is_empty() {
            return JoinEdges::default();
        }
        let first = self.units.partition_point(|u| u.bytes.start < bytes.start);
        let before = self.units.get(first).is_some_and(|u| u.bytes.start < bytes.end && u.edges.before);
        let last = self.units.partition_point(|u| u.bytes.start < bytes.end);
        let after = last > 0 && self.units[last - 1].bytes.start >= bytes.start && self.units[last - 1].edges.after;
        JoinEdges { before, after }
    }

    /// The ligature whose lam-to-alef span holds byte `at` strictly inside: a range that starts
    /// there holds the pair's alef side, one that ends there its lam side.
    pub(crate) fn ligature_at(&self, at: usize) -> Option<&Ligature> {
        let i = self.ligatures.partition_point(|l| l.alef.end <= at);
        self.ligatures.get(i).filter(|l| l.lam.start < at)
    }

    /// Whether `bytes` lies in upright cursive text.
    fn upright_at(&self, bytes: &Range<usize>) -> bool {
        let i = self.upright.partition_point(|r| r.end <= bytes.start);
        self.upright.get(i).is_some_and(|r| r.start <= bytes.start && bytes.end <= r.end)
    }

    /// True when some participant inside `bytes` joins the one before it, also inside.
    fn joins_inside(&self, bytes: Range<usize>) -> bool {
        let first = self.units.partition_point(|u| u.bytes.start <= bytes.start);
        self.units[first..].iter().take_while(|u| u.bytes.start < bytes.end).any(|u| u.edges.before)
    }

    /// A measurer that charges a standalone ZWJ (a scalar counter) gets the plain
    /// source slice; it cannot report contextual metrics anyway. Asked once per font.
    fn shapes(&self, measurer: &mut dyn TextMeasurer, font: &FontSpec) -> bool {
        let mut known = self.zwj_free.borrow_mut();
        if let Some(&(_, free)) = known.iter().find(|(f, _)| f == font) {
            return free;
        }
        let free = measurer.measure_width(font, "\u{200D}") == 0.0;
        known.push((font.clone(), free));
        free
    }
}

/// The ordinary shaping query for a logical slice: a ZWJ on each edge an outside
/// participant joins, unless an authored ZWJ already gives that context.
pub(crate) fn shaping_input(logical: &str, edges: JoinEdges) -> Cow<'_, str> {
    let lead = edges.before && !logical.starts_with(ZWJ);
    let trail = edges.after && !logical.ends_with(ZWJ);
    if !lead && !trail {
        return Cow::Borrowed(logical);
    }
    let mut query = String::with_capacity(logical.len() + 6);
    if lead { query.push(ZWJ); }
    query.push_str(logical);
    if trail { query.push(ZWJ); }
    Cow::Owned(query)
}

/// The width of `segs.buf[bytes]` in its joining context. Upright cursive text measures each
/// grapheme cluster alone. A range that cuts a shared lam-alef takes half the pair's single
/// query for each base it holds (the interface reports no ligature caret) and nothing for the
/// marks; the rest of the range measures as usual.
pub(crate) fn measure_range(
    measurer: &mut dyn TextMeasurer,
    font: &FontSpec,
    segs: &Segs,
    bytes: Range<usize>,
    plan: &JoiningPlan,
) -> f32 {
    if !plan.upright.is_empty() && plan.upright_at(&bytes) {
        return crate::line_break::grapheme_indices(&segs.buf[bytes]).map(|(_, g)| measurer.measure_width(font, g)).sum();
    }
    let shared = |at: usize| plan.ligature_at(at).filter(|l| l.shared);
    let (lead, trail) = (shared(bytes.start), shared(bytes.end));
    let edges = plan.edges(bytes.clone());
    if (lead.is_none() && trail.is_none() && edges == JoinEdges::default()) || !plan.shapes(measurer, font) {
        return measurer.measure_width(font, &segs.buf[bytes]);
    }
    if lead.is_none() && trail.is_none() {
        return measurer.measure_width(font, &shaping_input(&segs.buf[bytes], edges));
    }
    let mut share = |l: &Ligature| {
        let bases = usize::from(bytes.contains(&l.lam.start)) + usize::from(bytes.contains(&l.alef.start));
        if bases == 0 { return 0.0; }
        measurer.measure_width(font, &shaping_input(&segs.buf[l.lam.start..l.alef.end], l.edges)) * bases as f32 / 2.0
    };
    if let (Some(a), Some(b)) = (lead, trail) {
        if a.lam.start == b.lam.start {
            return share(a);
        }
    }
    let mut width = lead.map_or(0.0, &mut share) + trail.map_or(0.0, &mut share);
    let (start, end) = (lead.map_or(bytes.start, |l| l.alef.end), trail.map_or(bytes.end, |l| l.lam.start));
    if start < end {
        width += measure_range(measurer, font, segs, start..end, plan);
    }
    width
}

/// What a cut at byte `at` of the standalone logical `text` separates: whether the
/// participants on either side join, and whether they are a lam and the alef it ligates with.
pub(crate) fn join_at(text: &str, at: usize) -> (bool, bool) {
    use JoiningType::*;
    let prev = text[..at].chars().rev().find(|&c| joining_type(c) != T);
    let next = text[at..].chars().find(|&c| joining_type(c) != T);
    let joined = prev.is_some_and(|c| matches!(joining_type(c), D | C)) && next.is_some_and(|c| matches!(joining_type(c), R | D | C));
    (joined, joined && prev == Some('\u{0644}') && next.is_some_and(|c| matches!(c, '\u{0622}' | '\u{0623}' | '\u{0625}' | '\u{0627}')))
}

/// Lam-alef ligatures cut by the edges of the shaping unit at `bytes`: the one whose span the
/// unit opens inside (its alef side), and the one it closes inside (its lam side), each named by
/// its lam's byte offset. A unit holding only marks between the two bases has both. Only the
/// plan's own pairs count: their letters and marks paint alike, whichever items hold them.
pub(crate) fn ligature_edges(segs: &Segs, bytes: Range<usize>) -> (Option<u32>, Option<u32>) {
    let plan = &segs.joining;
    if plan.ligatures.is_empty() || bytes.is_empty() {
        return (None, None);
    }
    let id = |at: usize| plan.ligature_at(at).map(|l| l.lam.start as u32);
    (id(bytes.start), id(bytes.end))
}

/// The first scalar of the text after the item at `rest`, across inline box edges.
pub(crate) fn next_text_char(rest: &[InlineItem<'_>]) -> Option<char> {
    for item in rest {
        match item {
            InlineItem::Text { text, .. } => if let Some(c) = text.chars().next() { return Some(c) },
            InlineItem::Open { .. } | InlineItem::Close => {}
            _ => return None,
        }
    }
    None
}

/// Plans joining and settles every contextual width before hanging and autospace:
/// words joined across an edge are remeasured, `overflow-wrap: anywhere` words with an
/// internal join become one segment per grapheme (so intrinsic sizing reads their
/// contextual advances), and tab stops follow the corrected widths.
pub(crate) fn apply_joining(ctx: &mut Ctx, segs: &mut Segs, block: &BoxNode<'_>, basis: f32) {
    let plan = plan_joining(segs, block, basis);
    if plan.units.is_empty() && plan.upright.is_empty() {
        segs.joining = plan;
        return;
    }
    let mut changed = false;
    let old = std::mem::take(&mut segs.segs);
    let mut out = Vec::with_capacity(old.len());
    for seg in old {
        let joined = seg.kind == SegKind::Word && seg.start < seg.end;
        // A word joined inside or to a neighbour measures each grapheme in its context, so
        // min-content reads contextual advances.
        let range = seg.start..seg.end;
        if joined && seg.split == SPLIT_OVERFLOW_MIN && (plan.joins_inside(range.clone()) || plan.edges(range) != JoinEdges::default()) {
            split_graphemes(ctx, segs, &plan, seg, &mut out);
            changed = true;
            continue;
        }
        let mut seg = seg;
        // Marks alone between a shared lam-alef's bases join nothing themselves, but the pair's
        // one query already holds them.
        let in_pair = || plan.ligature_at(seg.start).is_some_and(|l| l.shared);
        if joined && (plan.edges(seg.start..seg.end) != JoinEdges::default() || plan.upright_at(&(seg.start..seg.end)) || in_pair()) {
            let width = measure_range(ctx.measurer, &segs.fonts[seg.font].font, segs, seg.start..seg.end, &plan);
            changed |= width != seg.width;
            seg.width = width;
        }
        out.push(seg);
    }
    segs.segs = out;
    if changed && segs.segs.iter().any(|s| s.split == SPLIT_TAB && s.tab_stop > 0.0) {
        let half_ch = ctx.measurer.measure_width(&segs.fonts[0].font, "0") / 2.0;
        let mut x = 0.0;
        for s in &mut segs.segs {
            match s.kind {
                SegKind::Break => x = 0.0,
                SegKind::Space if s.split == SPLIT_TAB && s.tab_stop > 0.0 => {
                    s.width = tab_advance(x, s.tab_stop, half_ch);
                    x += s.width;
                }
                SegKind::Word | SegKind::Space => x += s.width,
                _ => {}
            }
        }
    }
    segs.joining = plan;
}

/// One segment per extended grapheme, each with its contextual advance. Breaks,
/// hyphenation and edge flags stay on the original edges; the internal boundaries are
/// overflow-only opportunities that count for min-content.
fn split_graphemes(ctx: &mut Ctx, segs: &Segs, plan: &JoiningPlan, seg: Seg, out: &mut Vec<Seg>) {
    let font = &segs.fonts[seg.font].font;
    let mut pos = seg.start;
    while pos < seg.end {
        let next = seg.start + crate::line_break::next_grapheme_end(&segs.buf[seg.start..seg.end], pos - seg.start);
        let (first, last) = (pos == seg.start, next >= seg.end);
        let width = measure_range(ctx.measurer, font, segs, pos..next, plan);
        let mut piece = Seg { start: pos, end: next, width, split: SPLIT_OVERFLOW, ..seg.clone() };
        if !first {
            piece.break_before = false;
            piece.autospace_before = 0.0;
        }
        if !last {
            piece.break_after = false;
            piece.ov_break_depth = 0;
            piece.overflow_min_break_after = true;
            piece.hyphen_start = 0;
            piece.hyphen_end = 0;
            piece.intrinsic_hang = 0.0;
            piece.autospace_barrier_after = false;
        }
        out.push(piece);
        pos = next;
    }
}
