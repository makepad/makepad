#![forbid(unsafe_code)]
//! Projection of a vertical box's lines into physical columns (CSS Writing Modes 4 §§5–7).
//!
//! The inline formatting context breaks a vertical box's lines along a horizontal line-breaker
//! axis. [`VerticalLineMap`] maps that axis onto physical columns and [`project_lines`] moves line
//! boxes, text runs, inline box pieces and atoms through it. The vertical BFC (`bfc_wm`) and the
//! multicol fragmenter (`multicol_frag`) both project with these two, so a column places its
//! glyphs the same way in either.
//!
//! Paint turns each text fragment of a projected line inside its physical cell. Each grapheme
//! cluster of every script is a projection unit with its own used advance (tab residuals,
//! justification and letter-spacing stay on the piece that has them). A cursive cluster keeps its
//! joins through its own shaping record: its logical text, the joins on its two edges, and a
//! ligature id that lets a lam-alef pair split between two clusters draw once. Paint decides each
//! unit's orientation from the owner's `text-orientation` and, in `mixed`, the unit's base
//! (UAX #50 `U`/`Tu` upright); an upright unit centers its unturned advance in the cell, so the
//! line records each unit's natural horizontal advance before the axes swap
//! ([`ProjectedLine::natural`]). Placement gives no vertical advance: upright glyphs still
//! advance by their horizontal measure.

use crate::bfc::Ctx;
use crate::bidi_line::PARA_RTL_BIT;
use crate::inline_segs::{join_at, shaping_input, stands_upright, JoinEdges};
use crate::paintable::{Frag, FragItem, FragLine, FragText, LineShaping, PaintContent, ProjectedLine, ShapingSource, VerticalBaselines};
use crate::text_combine::Combine;
use crate::writing_flex_pos::TabRuns;
use makepad_web_css::{ComputedStyle, WritingMode, WritingSpace};
use makepad_web_types::{FontSpec, Point, Rect, Size, TextMeasurer};
use std::sync::Arc;

/// Maps the line breaker's coordinates into a vertical box (Writing Modes 3 §§6–7). The
/// breaker measures `u` along a line and `v` across lines from the line-over side; the
/// IFC has already put the line in visual order, so `u` needs no further reversal.
#[derive(Clone, Copy)]
pub(crate) struct VerticalLineMap {
    pub(crate) ws: WritingSpace,
    /// The physical content-box origin, relative to the border box.
    pub(crate) origin: Point,
    /// The content box's inline extent (its height) and block extent (its width).
    pub(crate) inline: f32,
    pub(crate) block: f32,
}

impl VerticalLineMap {
    /// The physical rectangle of a line-breaker rectangle `r` on `line`. Columns stack from
    /// the block-start edge; the line-over side is physically right except in sideways-lr,
    /// whose inline axis also runs bottom to top.
    pub(crate) fn rect(&self, line: Rect, r: Rect) -> Rect {
        let v = if self.ws.mode == WritingMode::VerticalLr { line.y + line.bottom() - r.bottom() } else { r.y };
        let x = if self.ws.mode.is_block_rtl() { self.block - v - r.height } else { v };
        let y = if self.ws.mode == WritingMode::SidewaysLr { self.inline - r.right() } else { r.x };
        Rect::new(self.origin.x + x, self.origin.y + y, r.height, r.width)
    }

    /// The physical x of a block-axis distance `v` from the block-start edge.
    pub(crate) fn block_edge(&self, v: f32) -> f32 {
        self.origin.x + if self.ws.mode.is_block_rtl() { self.block - v } else { v }
    }

    /// The physical y of a line-breaker pen position.
    pub(crate) fn pen(&self, u: f32) -> f32 {
        self.origin.y + if self.ws.mode == WritingMode::SidewaysLr { self.inline - u } else { u }
    }
}

/// Whether the clusters of a run in `mode` keep their cursive joins: everywhere but under
/// `text-orientation: upright` in `vertical-*`, which stands every cluster up on its own. The
/// line breaker measured such text cluster by cluster too ([`stands_upright`]).
fn joins_in_column(mode: WritingMode, style: &ComputedStyle) -> bool {
    !stands_upright(mode, style)
}

/// The clusters a vertical run is projected in, with their byte starts: the IFC's extended
/// grapheme clusters, so a mark or extender stays on its base, a flag's regional indicators and
/// a decomposed Hangul syllable's jamo stay one cell.
fn projection_clusters(text: &str) -> Vec<(usize, &str)> {
    crate::line_break::grapheme_indices(text).collect()
}

/// Splits a run's used advance `width` over its clusters' `natural` advances. Both line builders
/// end a run after the one piece they widen or trim (a justification opportunity, a tab stop,
/// letter-spacing at a boundary or the line end), and justification widens no piece before a
/// line's last tab, so every earlier cluster keeps its natural advance and origin. The difference
/// is that last piece's on any line, whatever its alignment: when the run ends in a tab stop
/// (`tab_last`) the tab's alone, so a space before it keeps its width; otherwise the run's
/// trailing word separators', which one justified piece holds. A trim longer than that takes
/// clusters from the end.
fn used_advances(clusters: &[(usize, &str)], natural: &[f32], width: f32, tab_last: bool) -> Vec<f32> {
    let mut advances = natural.to_vec();
    let extra = width - advances.iter().sum::<f32>();
    if extra > crate::bfc::EPS {
        let space = |&&(_, c): &&(usize, &str)| c.chars().all(char::is_whitespace);
        let n = advances.len();
        let trailing = if tab_last { 1 } else { clusters.iter().rev().take_while(space).count() }.clamp(1, n.max(1));
        for a in &mut advances[n.saturating_sub(trailing)..] { *a += extra / trailing as f32; }
    } else if extra < -crate::bfc::EPS {
        let mut cut = -extra;
        for a in advances.iter_mut().rev() {
            let take = cut.min(*a);
            (*a, cut) = (*a - take, cut - take);
            if cut <= 0.0 { break; }
        }
    }
    advances
}

/// One shaping record per visual cluster of a run whose unit is `s`: the cluster's logical text;
/// at the unit's logical ends its outside joins and split ligatures, inside it the joins the unit
/// has there; and a fresh id from `ids` shared by a lam and alef the run holds both of. `None`
/// when the clusters do not map onto the unit's logical clusters byte for byte.
fn cluster_sources(s: &ShapingSource, clusters: &[(usize, &str)], rtl: bool, ids: &mut u32) -> Option<Vec<ShapingSource>> {
    let logical = &*s.logical;
    let len = logical.len();
    // Each visual cluster's logical byte range: a right-to-left run reversed its clusters.
    let mut at = if rtl { len } else { 0 };
    let mut ranges = Vec::with_capacity(clusters.len());
    for &(_, c) in clusters {
        let r = if rtl { at.checked_sub(c.len())?..at } else { at..at + c.len() };
        let text = logical.get(r.clone())?;
        let same = if rtl { crate::bidi::reverse_and_mirror_rtl(text) == c } else { text == c };
        if !same {
            return None;
        }
        at = if rtl { r.start } else { r.end };
        ranges.push(r);
    }
    if at != if rtl { 0 } else { len } {
        return None;
    }
    let mut out: Vec<ShapingSource> = ranges.iter().map(|r| {
        let (before, ligature_before) = if r.start == 0 { (s.before, s.ligature_before) } else { (join_at(logical, r.start).0, None) };
        let (after, ligature_after) = if r.end == len { (s.after, s.ligature_after) } else { (join_at(logical, r.end).0, None) };
        ShapingSource { logical: Arc::from(&logical[r.clone()]), before, after, ligature_before, ligature_after }
    }).collect();
    for (k, r) in ranges.iter().enumerate() {
        if r.end < len && join_at(logical, r.end).1 {
            // The alef is the next logical cluster: visually before a right-to-left lam.
            let Some(alef) = (if rtl { k.checked_sub(1) } else { Some(k + 1) }) else { continue };
            out[k].ligature_after = Some(*ids);
            out[alef].ligature_before = Some(*ids);
            *ids -= 1;
        }
    }
    Some(out)
}

/// The natural advances of a run's clusters in their joining context, each record's own query: a
/// lam-alef pair split between two clusters of the run measures once and each takes half; a
/// cluster whose ligature partner is in another run takes what the run's `width` leaves. A
/// measurer that charges a standalone ZWJ counts scalars, as the line breaker found: it gets
/// each cluster's plain text. A pair's two records are neighbours in the run, in either visual
/// order, so each record looks at most one cluster either way.
fn shaped_advances(measurer: &mut dyn TextMeasurer, font: &FontSpec, sources: &[Option<ShapingSource>], clusters: &[(usize, &str)],
    width: f32) -> Vec<f32> {
    let mut out = vec![0.0; sources.len()];
    let mut outside = Vec::new();
    let shapes = measurer.measure_width(font, "\u{200D}") == 0.0;
    let mut measure = |text: &str, edges: JoinEdges| {
        if shapes { measurer.measure_width(font, &shaping_input(text, edges)) } else { measurer.measure_width(font, text) }
    };
    let near = |k: usize, id: u32, lam: bool| [k.wrapping_sub(1), k + 1].into_iter()
        .find(|&j| sources.get(j).and_then(Option::as_ref).is_some_and(|o| (if lam { o.ligature_after } else { o.ligature_before }) == Some(id)));
    for (k, s) in sources.iter().enumerate() {
        // A cluster without a record (beside a marker's cursive span) measures alone.
        let Some(s) = s else {
            out[k] = measure(clusters[k].1, JoinEdges::default());
            continue;
        };
        let (alef, lam) = (s.ligature_after.and_then(|id| near(k, id, false)), s.ligature_before.and_then(|id| near(k, id, true)));
        if (s.ligature_after.is_some() && alef.is_none()) || (s.ligature_before.is_some() && lam.is_none()) {
            outside.push(k);
        } else if let Some(j) = alef {
            let Some(a) = &sources[j] else { continue };
            let pair = format!("{}{}", s.logical, a.logical);
            let half = measure(&pair, JoinEdges { before: s.before, after: a.after }) / 2.0;
            (out[k], out[j]) = (half, half);
        } else if lam.is_none() {
            out[k] = measure(&s.logical, JoinEdges { before: s.before, after: s.after });
        }
    }
    if !outside.is_empty() {
        let left = (width - out.iter().sum::<f32>()).max(0.0) / outside.len() as f32;
        outside.into_iter().for_each(|k| out[k] = left);
    }
    out
}

/// A projection unit: its byte start in the run, its text, used and natural advances, and its
/// own shaping record.
type Unit<'t> = (usize, &'t str, f32, f32, Option<ShapingSource>, bool);

/// The projection units of run `t`, one per cluster. A run with a shaping record splits it per
/// cluster ([`cluster_sources`]) and measures each cluster in its joining context; any other run
/// measures each cluster alone. The run's used advance is then split over its clusters. A
/// `text-combine-upright` composition is one unit whose natural advance is its glyphs' width.
fn units<'t>(ctx: &mut Ctx, t: &'t FragText, combine: Option<Combine>, source: Option<ShapingSource>, tab_last: bool, ids: &mut u32) -> Vec<Unit<'t>> {
    if let Some(combine) = combine {
        return combined_units(ctx, t, combine, tab_last);
    }
    let font = ctx.fonts.get(t.font_id);
    let clusters = projection_clusters(&t.text);
    let sources = match source {
        Some(_) if t.logical_idx == u32::MAX => marker_sources(&clusters, ids),
        Some(s) => cluster_sources(&s, &clusters, t.rtl_visual, ids).map(|v| v.into_iter().map(Some).collect()),
        None => None,
    };
    let natural: Vec<f32> = match &sources {
        Some(sources) => shaped_advances(&mut *ctx.measurer, font, sources, &clusters, t.rect.width),
        None => clusters.iter().map(|&(_, c)| ctx.measurer.measure_width(font, c)).collect(),
    };
    let used = used_advances(&clusters, &natural, t.rect.width, tab_last);
    let mut sources = sources.map(Vec::into_iter);
    clusters.iter().zip(natural).zip(used).map(|((&(start, c), n), u)| (start, c, u, n, sources.as_mut().and_then(Iterator::next).flatten(), false)).collect()
}

/// [`units`] of a run whose style combines: its compositions whole, other clusters alone.
fn combined_units<'t>(ctx: &mut Ctx, t: &'t FragText, combine: Combine, tab_last: bool) -> Vec<Unit<'t>> {
    let font = ctx.fonts.get(t.font_id);
    let mut compositions = crate::text_combine::compositions(&t.text, combine).into_iter().peekable();
    let (mut clusters, mut advances, mut natural, mut combined) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut skip = 0;
    for (start, cluster) in projection_clusters(&t.text) {
        if start < skip { continue }
        let (text, advance, width, whole) = match compositions.next_if(|r| r.start == start) {
            Some(r) => {
                skip = r.end;
                let text = &t.text[r];
                (text, crate::text_combine::advance(font), crate::text_combine::glyph_width(&mut *ctx.measurer, font, text), true)
            }
            None => {
                let width = ctx.measurer.measure_width(font, cluster);
                (cluster, width, width, false)
            }
        };
        clusters.push((start, text));
        advances.push(advance);
        natural.push(width);
        combined.push(whole);
    }
    let used = used_advances(&clusters, &advances, t.rect.width, tab_last);
    clusters.into_iter().zip(used).zip(natural).zip(combined).map(|((((start, c), u), n), whole)| (start, c, u, n, None, whole)).collect()
}

/// The records of a generated marker's clusters, whose own record exists only if it holds cursive
/// text: each maximal span of cursive clusters shows a right-to-left run of the marker (held in
/// logical order by that record, as `paintable_shaping::marker_logical` orders it) and splits like a
/// right-to-left unit with no outside joins; any other cluster has none.
fn marker_sources(clusters: &[(usize, &str)], ids: &mut u32) -> Option<Vec<Option<ShapingSource>>> {
    let cursive = |c: &str| c.chars().next().is_some_and(crate::inline_segs::shapes_cursively);
    let mut out = Vec::with_capacity(clusters.len());
    let mut k = 0;
    while k < clusters.len() {
        if !cursive(clusters[k].1) {
            out.push(None);
            k += 1;
            continue;
        }
        let end = (k..clusters.len()).find(|&j| !cursive(clusters[j].1)).unwrap_or(clusters.len());
        let logical: String = clusters[k..end].iter().rev().map(|c| c.1).collect();
        let span = ShapingSource { logical: Arc::from(logical), before: false, after: false, ligature_before: None, ligature_after: None };
        out.extend(cluster_sources(&span, &clusters[k..end], true, ids)?.into_iter().map(Some));
        k = end;
    }
    Some(out)
}

fn union(a: Option<Rect>, r: Rect) -> Option<Rect> {
    Some(a.map_or(r, |a: Rect| {
        let (x, y) = (a.x.min(r.x), a.y.min(r.y));
        Rect::new(x, y, a.right().max(r.right()) - x, a.bottom().max(r.bottom()) - y)
    }))
}

/// Projects `lines` into physical columns through `map`. Every text run becomes its projection
/// units in line and source order; inline box pieces, atoms (from their line-breaker rectangles
/// `atoms`) and line boxes move with it; soft hyphens follow the piece that holds them. Each line
/// records its writing mode, baseline offset and unit advances, and its baseline becomes the
/// column's line-under edge, its bottom (CSS Align 3 §9.1). An inline box child with pieces takes
/// their union; the caller places any other child. Owner styles come from `children`, else `own`.
/// Each cursive cluster gets its own shaping record, under a fresh line-local id. Returns the
/// physical x of the first and last lines' baselines. Cost: one pass over the items, and one
/// width query per cluster (per lam-alef pair).
pub(crate) fn project_lines(ctx: &mut Ctx, lines: &mut [FragLine], children: &mut [Frag<'_>], atoms: &[Option<Rect>],
    own: &ComputedStyle, map: &VerticalLineMap, tabs: &TabRuns) -> Option<VerticalBaselines> {
    // The alphabetic baseline lies `baseline - rect.y` from a line's line-over edge in the line
    // breaker, physically right except in sideways-lr; a central baseline is the middle.
    let alphabetic = crate::writing_flex_pos::alphabetic_baseline(own);
    let over_left = map.ws.mode == WritingMode::SidewaysLr;
    let mut inline_boxes: Vec<Option<Rect>> = vec![None; children.len()];
    // Children a line item placed; any other child with a line-breaker rectangle (a float) moves
    // once, after the lines.
    let mut placed = vec![false; children.len()];
    let mut baselines: Option<VerticalBaselines> = None;
    for (l, line) in lines.iter_mut().enumerate() {
        let logical = line.rect;
        let shaping = line.shaping.take();
        // Fresh record ids above every unit's, and ligature ids counted down from the top.
        let mut next_idx = line.items.iter().filter_map(|i| match i {
            FragItem::Text(t) if t.logical_idx != u32::MAX => Some((t.logical_idx & !PARA_RTL_BIT) + 1),
            _ => None,
        }).max().unwrap_or(0);
        let mut ligature_ids = u32::MAX - 1;
        let mut records = Vec::new();
        let mut markers = Vec::new();
        let mut items = Vec::with_capacity(line.items.len());
        let mut natural = Vec::with_capacity(line.items.len());
        // Per source item: its first placed piece and the range of its pieces' byte starts in `starts`.
        let mut pieces_of = Vec::with_capacity(line.items.len());
        let mut starts = Vec::new();
        for (i, mut item) in std::mem::take(&mut line.items).into_iter().enumerate() {
            match &mut item {
                FragItem::Text(t) if !t.text.is_empty() => {
                    let joins = joins_in_column(map.ws.mode, t.owner.and_then(|o| children.get(o)).map_or(own, |c| &c.style));
                    // A generated marker keeps its sentinel id (`u32::MAX`) in a column, and each of
                    // its cursive clusters a marker record of its own, in line order.
                    let source = shaping.as_deref().filter(|_| joins).and_then(|s| s.source_of(t));
                    // A generated ellipsis (`u32::MAX`) may take an elided run's node and place: never a tab.
                    let tab_last = t.logical_idx != u32::MAX && tabs.get(&(l, i))
                        .is_some_and(|(n, w, s)| t.node == Some(*n) && *w == t.rect.width.to_bits() && *s == t.text);
                    let (first, from) = (items.len(), starts.len());
                    let mut u = t.rect.x;
                    let combine = crate::text_combine::of(t.owner.and_then(|o| children.get(o)).map_or(own, |c| &c.style));
                    for (start, text, used, nat, source, combined) in units(ctx, t, combine, source, tab_last, &mut ligature_ids) {
                        let rect = map.rect(logical, Rect::new(u, t.rect.y, used, t.rect.height));
                        let logical_idx = match source {
                            Some(source) if t.logical_idx == u32::MAX => {
                                markers.push((text.to_owned(), source));
                                t.logical_idx
                            }
                            Some(source) => {
                                records.push((next_idx, source));
                                next_idx += 1;
                                (next_idx - 1) | (t.logical_idx & PARA_RTL_BIT)
                            }
                            None => t.logical_idx,
                        };
                        items.push(FragItem::Text(FragText { rect, text: text.to_owned(), logical_idx, combined, ..*t }));
                        natural.push(nat);
                        starts.push(start);
                        u += used;
                    }
                    pieces_of.push((first, from..starts.len()));
                    continue;
                }
                FragItem::Text(t) => t.rect = map.rect(logical, t.rect),
                FragItem::InlineBox { child, rect } => {
                    *rect = map.rect(logical, *rect);
                    inline_boxes[*child] = union(inline_boxes[*child], *rect);
                }
                FragItem::Atomic { child } => {
                    if let Some(r) = atoms.get(*child).copied().flatten() {
                        let at = map.rect(logical, r);
                        children[*child].pos = Point::new(at.x, at.y);
                        placed[*child] = true;
                    }
                }
            }
            pieces_of.push((items.len(), starts.len()..starts.len()));
            natural.push(if let FragItem::Text(t) = &item { t.rect.height } else { 0.0 });
            items.push(item);
        }
        line.items = items;
        line.shaping = LineShaping::with_markers(records, markers);
        // A soft hyphen follows byte `at` of its item: it ends the last piece that starts before it.
        for (idx, at, _) in &mut line.soft_hyphens {
            let Some((first, range)) = pieces_of.get(*idx).cloned() else { continue };
            let starts = &starts[range];
            let k = starts.partition_point(|&s| s < *at).saturating_sub(1);
            (*idx, *at) = (first + k, at.saturating_sub(starts.get(k).copied().unwrap_or(0)));
        }
        line.rect = map.rect(logical, logical);
        let over = line.baseline - logical.y;
        let x = match (alphabetic, over_left) {
            (true, true) => line.rect.x + over,
            (true, false) => line.rect.right() - over,
            (false, _) => line.rect.x + line.rect.width * 0.5,
        };
        baselines = Some(baselines.map_or(VerticalBaselines { first: x, last: x }, |b| VerticalBaselines { last: x, ..b }));
        // A column has no y baseline: a horizontal context synthesizes it from the line-under
        // edge, its bottom (CSS Align 3 §9.1).
        line.baseline = line.rect.bottom();
        line.projection = Some(ProjectedLine { mode: map.ws.mode, baseline_from_over: over, natural });
    }
    for ((c, rect), (atom, done)) in children.iter_mut().zip(inline_boxes).zip(atoms.iter().zip(placed)) {
        if let (PaintContent::Inline, Some(r)) = (&c.content, rect) {
            (c.pos, c.size) = (Point::new(r.x, r.y), Size::new(r.width, r.height));
        } else if let (Some(r), false) = (atom, done) {
            // Outside any line box, a float's own block extent is its line.
            let at = map.rect(*r, *r);
            c.pos = Point::new(at.x, at.y);
        }
    }
    baselines
}
