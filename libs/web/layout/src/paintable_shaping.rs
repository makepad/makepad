#![forbid(unsafe_code)]
//! Shaping provenance carried beside a line's fragments until flattening.
//!
//! A bidi line emits each cursive shaping unit as its own fragment and records the unit's
//! logical text, outside joins and split lam-alef ligatures under the fragment's line-local
//! `logical_idx` (without the paragraph bit). Ellipsis, clamping, multicol slicing and
//! projection may cut, drop or move fragments in between. Where `text-overflow` cuts a unit, the
//! line builder rewrites its record from what the cut kept ([`rerecord_cuts`]), and records the
//! logical text of a custom marker it reordered. Flattening keeps a record while its fragment
//! holds the unit's text, or the logical start a block ellipsis keeps; a horizontal line then
//! coalesces logically contiguous right-to-left units of one source run into one
//! [`TextFragment`] whose `shaping_text` is their logical text with boundary ZWJs. A projected
//! line keeps one fragment per cluster, each with its own record. No record stores another
//! fragment's coordinates.
//!
//! A lam and an alef split between two units (`ع<span>ل</span>ا`, or two clusters of a column)
//! carry one ligature id, which layout gives them only where both paint alike. On one line the
//! pair's visually first fragment draws the ligature once over both fragments' joint extent
//! (`shaping_offset`, `shaping_advance`), in either visual order; the other fragment keeps its
//! source text and its box (each base has half the pair's advance) with an empty
//! `shaping_text`, so it inks nothing.

use super::*;
use crate::bidi_line::PARA_RTL_BIT;
use crate::bfc::Ctx;
use crate::inline_segs::{join_at, shapes_cursively, shaping_input, JoinEdges};
use makepad_web_css::WritingMode;
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};

/// The logical text of one shaping unit, whether its outside neighbours join it, and the
/// lam-alef ligatures split across its two logical ends (by an id the other unit also has).
#[derive(Clone, Debug)]
pub(crate) struct ShapingSource {
    pub(crate) logical: Arc<str>,
    pub(crate) before: bool,
    pub(crate) after: bool,
    /// The ligature whose alef opens this unit.
    pub(crate) ligature_before: Option<u32>,
    /// The ligature whose lam closes this unit.
    pub(crate) ligature_after: Option<u32>,
}

/// A line's shaping units, sorted by their line-local logical id, and the logical text of each
/// custom `text-overflow` marker on it, by the visual text it shows.
#[derive(Clone)]
pub(crate) struct LineShaping {
    pub(crate) runs: Vec<(u32, ShapingSource)>,
    pub(crate) markers: Vec<(String, ShapingSource)>,
}

/// The physical column a projecting layout path put the line in.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProjectedLine {
    pub(crate) mode: WritingMode,
    /// The line's baseline from its line-over edge, before projection.
    pub(crate) baseline_from_over: f32,
    /// Per line item, the natural horizontal advance its unit had before the axes swapped.
    pub(crate) natural: Vec<f32>,
}

impl LineShaping {
    pub(crate) fn new(runs: Vec<(u32, ShapingSource)>) -> Option<Box<Self>> {
        Self::with_markers(runs, Vec::new())
    }

    pub(crate) fn with_markers(mut runs: Vec<(u32, ShapingSource)>, markers: Vec<(String, ShapingSource)>) -> Option<Box<Self>> {
        if runs.is_empty() && markers.is_empty() {
            return None;
        }
        runs.sort_by_key(|r| r.0);
        Some(Box::new(LineShaping { runs, markers }))
    }

    /// The record of `t`: whole while `t` holds exactly its unit's text, the logical start a block
    /// ellipsis kept of it, or the first record of a custom marker showing `t`'s text (see
    /// [`MarkerCursor`] for a line's markers in order).
    pub(crate) fn source_of(&self, t: &FragText) -> Option<ShapingSource> {
        if t.logical_idx == u32::MAX {
            return self.markers.iter().find(|(visual, _)| *visual == t.text).map(|(_, s)| s.clone());
        }
        let i = self.runs.binary_search_by_key(&(t.logical_idx & !PARA_RTL_BIT), |r| r.0).ok()?;
        let source = &self.runs[i].1;
        let visual = visual(&source.logical, t.rtl_visual);
        if *visual == *t.text {
            return Some(source.clone());
        }
        logical_start(source, &t.text, t.rtl_visual)
    }
}

/// A line's marker records, taken in line order. A projected marker records each of its cursive
/// clusters in line order, and equal clusters may join differently: each marker item takes the
/// next record when that one shows its text. Otherwise (a horizontal line keeps one record per
/// distinct marker text) it takes the first record showing its text. O(records) once, then O(1)
/// per marker item.
pub(crate) struct MarkerCursor<'a> {
    markers: &'a [(String, ShapingSource)],
    next: usize,
    first: HashMap<&'a str, usize>,
}

impl<'a> MarkerCursor<'a> {
    pub(crate) fn new(markers: &'a [(String, ShapingSource)]) -> Self {
        let mut first = HashMap::with_capacity(markers.len());
        for (i, (visual, _)) in markers.iter().enumerate() {
            first.entry(visual.as_str()).or_insert(i);
        }
        MarkerCursor { markers, next: 0, first }
    }

    pub(crate) fn take(&mut self, text: &str) -> Option<ShapingSource> {
        let i = match self.markers.get(self.next) {
            Some((visual, _)) if visual == text => {
                self.next += 1;
                self.next - 1
            }
            _ => *self.first.get(text)?,
        };
        Some(self.markers[i].1.clone())
    }
}

fn visual(logical: &str, rtl: bool) -> Cow<'_, str> {
    if rtl { Cow::Owned(crate::bidi::reverse_and_mirror_rtl(logical)) } else { Cow::Borrowed(logical) }
}

/// Unit `source` cut to its logical clusters `range`: the outside join and ligature of each
/// logical end that survived, and at a cut the join the unit had there, as shaping before the
/// cut gave it.
fn cut(source: &ShapingSource, range: std::ops::Range<usize>) -> ShapingSource {
    let logical = &*source.logical;
    let (before, ligature_before) = if range.start == 0 { (source.before, source.ligature_before) } else { (join_at(logical, range.start).0, None) };
    let (after, ligature_after) = if range.end == logical.len() { (source.after, source.ligature_after) } else { (join_at(logical, range.end).0, None) };
    ShapingSource { logical: Arc::from(&logical[range]), before, after, ligature_before, ligature_after }
}

/// The byte offsets of `s`'s grapheme cluster boundaries, both ends included.
fn cluster_bounds(s: &str) -> Vec<usize> {
    crate::line_break::grapheme_indices(s).map(|(i, _)| i).chain(std::iter::once(s.len())).collect()
}

/// What a block ellipsis leaves of a unit: always its logical start (`line_ellipsis_block` keeps
/// the logical prefix that fits and trims the logical end), here `kept` in visual order.
fn logical_start(source: &ShapingSource, kept: &str, rtl: bool) -> Option<ShapingSource> {
    let logical = &*source.logical;
    let n = kept.len();
    if n == 0 || n >= logical.len() || !cluster_bounds(logical).contains(&n) {
        return None;
    }
    (*visual(&logical[..n], rtl) == *kept).then(|| cut(source, 0..n))
}

/// The logical clusters of `logical` that a fragment showing visual bytes `kept` of it holds.
fn logical_range(logical: &str, kept: std::ops::Range<usize>, rtl: bool) -> Option<std::ops::Range<usize>> {
    if !rtl {
        return Some(kept);
    }
    // A right-to-left run shows its logical clusters in reverse.
    let shown = visual(logical, true);
    let (vis, log) = (cluster_bounds(&shown), cluster_bounds(logical));
    let (i, j) = (vis.binary_search(&kept.start).ok()?, vis.binary_search(&kept.end).ok()?);
    let n = log.len() - 1;
    Some(log[n - j]..log[n - i])
}

/// The text and rectangle of each recorded unit on a line, by line-local id, before
/// `text-overflow` may cut it.
pub(crate) fn before_cuts(items: &[FragItem], shaping: Option<&LineShaping>) -> Vec<(u32, String, Rect)> {
    let Some(line) = shaping else { return Vec::new() };
    items.iter().filter_map(|i| match i {
        FragItem::Text(t) if t.logical_idx != u32::MAX => {
            let key = t.logical_idx & !PARA_RTL_BIT;
            line.runs.binary_search_by_key(&key, |r| r.0).is_ok().then(|| (key, t.text.clone(), t.rect))
        }
        _ => None,
    }).collect()
}

/// The shaping text of a marker showing `visual`: its visual order, with each maximal span of
/// cursive clusters (a right-to-left run of the marker's own bidi resolution) back in logical
/// order, which paint mirrors as it draws. A left-to-right `A` beside Arabic thus keeps the side
/// the marker's resolved order gives it.
pub(crate) fn marker_logical(visual: &str) -> String {
    let mut out = String::with_capacity(visual.len());
    let mut span: Vec<&str> = Vec::new();
    for (_, g) in crate::line_break::grapheme_indices(visual) {
        if g.chars().next().is_some_and(shapes_cursively) {
            span.push(g);
            continue;
        }
        span.drain(..).rev().for_each(|c| out.push_str(c));
        out.push_str(g);
    }
    span.drain(..).rev().for_each(|c| out.push_str(c));
    out
}

/// The collapsed custom `text-overflow` strings of `style` that hold cursive text.
fn custom_markers(style: &makepad_web_css::ComputedStyle) -> Vec<String> {
    use makepad_web_css::tokenizer::{tokenize, Token};
    let ext = style.box_style.ext.as_deref();
    let mut out: Vec<String> = ext.and_then(|e| e.extra(makepad_web_css::PropId::TextOverflow)).map_or(Vec::new(), |pair| {
        tokenize(pair).into_iter().filter_map(|t| match t { Token::String(s) => Some(crate::text_transform::collapse_ellipsis_string(&s)), _ => None }).collect()
    });
    out.extend(ext.and_then(|e| e.text_overflow_str.as_deref()).map(crate::text_transform::collapse_ellipsis_string));
    out.retain(|c| c.chars().any(shapes_cursively));
    out
}

/// Rewrites the record of every unit `text-overflow` cut on a line, from each fragment's text
/// and rectangle before the cut (`before`, by line-local id). A one-sided cut leaves the far
/// edge where it was, even when a protected cluster wider than the room moves the cut edge
/// outward, so the anchored edge tells which side was cut even where the text repeats; with both
/// edges or neither anchored, the side of the line's marker tells. A fragment cut at both edges
/// keeps the slice its left cut's width leaves. Also records the logical text of each custom
/// marker of `style` the line shows, which the ellipsis reordered for a paragraph of direction
/// `rtl`. Nothing happens on a line the ellipsis left alone. Cost: the saved records are indexed
/// once and each fragment is looked up in constant time; a two-edge cut of repeating text
/// measures one prefix per candidate.
pub(crate) fn rerecord_cuts(ctx: &mut Ctx, shaping: &mut Option<Box<LineShaping>>, before: &[(u32, String, Rect)],
    items: &[FragItem], style: &makepad_web_css::ComputedStyle, rtl: bool) {
    // Line-local ids are dense from zero.
    let mut index: Vec<Option<usize>> = Vec::new();
    for (k, b) in before.iter().enumerate() {
        let key = b.0 as usize;
        if index.len() <= key { index.resize(key + 1, None); }
        index[key] = Some(k);
    }
    let saved = |t: &FragText| index.get((t.logical_idx & !PARA_RTL_BIT) as usize).copied().flatten().map(|k| &before[k]);
    let changed = |t: &FragText| t.logical_idx == u32::MAX || saved(t).is_some_and(|(_, old, was)| *old != t.text || was.width != t.rect.width);
    if !items.iter().any(|i| matches!(i, FragItem::Text(t) if changed(t))) {
        return;
    }
    let markers: Vec<Rect> = items.iter().filter_map(|i| match i {
        FragItem::Text(t) if t.logical_idx == u32::MAX => Some(t.rect),
        _ => None,
    }).collect();
    let mut customs: Option<Vec<String>> = None;
    for item in items {
        let FragItem::Text(t) = item else { continue };
        if t.logical_idx == u32::MAX {
            let customs = customs.get_or_insert_with(|| custom_markers(style));
            if !customs.iter().any(|c| crate::bidi::reorder_string(c, u8::from(rtl)) == t.text) { continue }
            let source = ShapingSource { logical: Arc::from(marker_logical(&t.text)), before: false, after: false, ligature_before: None, ligature_after: None };
            let line = shaping.get_or_insert_with(|| Box::new(LineShaping { runs: Vec::new(), markers: Vec::new() }));
            if !line.markers.iter().any(|(v, _)| *v == t.text) {
                line.markers.push((t.text.clone(), source));
            }
            continue;
        }
        let key = t.logical_idx & !PARA_RTL_BIT;
        let Some((_, old, was)) = saved(t) else { continue };
        let Some(line) = shaping.as_mut() else { continue };
        let Ok(i) = line.runs.binary_search_by_key(&key, |r| r.0) else { continue };
        let (o, n) = (old.len(), t.text.len());
        if t.text == *old || n == 0 || n > o {
            continue;
        }
        let fits = |a: usize| old.get(a..a + n) == Some(t.text.as_str());
        let near = |a: f32, b: f32| (a - b).abs() < 0.01;
        // Whether the left edge was cut, from the anchored edge, else from the marker beside it.
        let left_cut = match (near(t.rect.x, was.x), near(t.rect.right(), was.right())) {
            (true, false) => Some(false),
            (false, true) => Some(true),
            _ => {
                let (left, right) = (markers.iter().any(|m| m.right() <= t.rect.x + 0.01), markers.iter().any(|m| m.x >= t.rect.right() - 0.01));
                (left != right).then_some(left)
            }
        };
        let at = match left_cut {
            Some(false) => fits(0).then_some(0),
            Some(true) => fits(o - n).then_some(o - n),
            None => {
                let mut best: Option<(f32, usize)> = None;
                for a in (1..o - n).filter(|&a| old.is_char_boundary(a) && fits(a)) {
                    let off = (ctx.measurer.measure_width(ctx.fonts.get(t.font_id), &old[..a]) - (t.rect.x - was.x)).abs();
                    if best.is_none_or(|(d, _)| off < d) { best = Some((off, a)); }
                }
                best.map(|(_, a)| a)
            }
        };
        let source = &line.runs[i].1;
        if let Some(range) = at.and_then(|a| logical_range(&source.logical, a..a + n, t.rtl_visual)) {
            line.runs[i].1 = cut(source, range);
        }
    }
}

/// The text fragment of `t`, item `item` of its line. A projected run's rectangle is physical:
/// its logical width, the used advance, is then its height.
pub(super) fn text_fragment(t: FragText, owner: usize, by: Point, projection: Option<&ProjectedLine>, item: usize) -> TextFragment {
    let natural = match projection {
        Some(p) => p.natural.get(item).copied().unwrap_or(t.rect.height),
        None => t.rect.width,
    };
    TextFragment {
        node: t.node,
        owner,
        rect: shift(t.rect, by),
        local_y: t.rect.y,
        text: t.text,
        font_id: t.font_id,
        color: t.color,
        decoration: t.decoration,
        shaping_text: None,
        projected_mode: projection.map(|p| p.mode),
        combined: t.combined,
        trimmed: t.trimmed,
        baseline_from_over: projection.map_or(0.0, |p| p.baseline_from_over),
        natural_horizontal_advance: natural,
        shaping_offset: 0.0,
        shaping_advance: 0.0,
    }
}

/// The shaping group being built: the fragment that draws it, its logically first unit's id,
/// its logical text in parts (joined once, when it is finished), its outside joins and
/// ligatures, and the fragments of a split ligature that ink nothing.
struct Group {
    out: usize,
    first_idx: u32,
    rtl: bool,
    parts: VecDeque<Arc<str>>,
    edges: JoinEdges,
    ligature_before: Option<u32>,
    ligature_after: Option<u32>,
    continuations: Vec<usize>,
}

impl Group {
    fn new(out: usize, first_idx: u32, rtl: bool, s: ShapingSource) -> Self {
        let edges = JoinEdges { before: s.before, after: s.after };
        let (ligature_before, ligature_after) = (s.ligature_before, s.ligature_after);
        Group { out, first_idx, rtl, parts: VecDeque::from([s.logical]), edges, ligature_before, ligature_after, continuations: Vec::new() }
    }

    /// Adds unit `s` at the group's logical start (`before`) or end.
    fn join(&mut self, s: ShapingSource, before: bool) {
        if before {
            self.parts.push_front(s.logical);
            (self.edges.before, self.ligature_before) = (s.before, s.ligature_before);
        } else {
            self.parts.push_back(s.logical);
            (self.edges.after, self.ligature_after) = (s.after, s.ligature_after);
        }
    }
}

/// The joint extent of a group's fragments along its line, as `(offset, advance)` from the
/// drawing fragment's own start in its run direction: physical x on a horizontal line, y down a
/// column, and y up a `sideways-lr` column.
fn joint_extent(out: &[LineItem], g: &Group, mode: Option<WritingMode>) -> Option<(f32, f32)> {
    let rect = |i: usize| match &out[i] { LineItem::Text(t) => Some(t.rect), _ => None };
    let head = rect(g.out)?;
    let column = !matches!(mode, None | Some(WritingMode::HorizontalTb));
    let (lo, hi) = std::iter::once(g.out).chain(g.continuations.iter().copied()).filter_map(rect).fold(
        (f32::INFINITY, f32::NEG_INFINITY),
        |(lo, hi), r| if column { (lo.min(r.y), hi.max(r.bottom())) } else { (lo.min(r.x), hi.max(r.right())) },
    );
    let offset = match mode {
        _ if !column => lo - head.x,
        Some(WritingMode::SidewaysLr) => head.bottom() - hi,
        _ => lo - head.y,
    };
    Some((offset, hi - lo))
}

fn finish(group: Option<Group>, out: &mut [LineItem], mode: Option<WritingMode>) {
    let Some(g) = group else { return };
    let extent = if g.continuations.is_empty() { None } else { joint_extent(out, &g, mode) };
    let logical: Cow<str> = match g.parts.len() {
        1 => Cow::Borrowed(&g.parts[0]),
        _ => {
            let mut text = String::with_capacity(g.parts.iter().map(|p| p.len()).sum());
            g.parts.iter().for_each(|p| text.push_str(p));
            Cow::Owned(text)
        }
    };
    let query = shaping_input(&logical, g.edges);
    let LineItem::Text(t) = &mut out[g.out] else { return };
    if let Some((offset, advance)) = extent {
        (t.shaping_offset, t.shaping_advance) = (offset, advance);
    }
    // An isolated unit that reads the same both ways needs nothing beside its text.
    if *query == *t.text {
        return;
    }
    t.shaping_text = Some(match (query, &logical) {
        (Cow::Borrowed(_), Cow::Borrowed(_)) => g.parts[0].clone(),
        (query, _) => Arc::from(query.as_ref()),
    });
}

/// Same source run, same paint, visually adjacent.
fn continues(a: &TextFragment, b: &TextFragment) -> bool {
    a.node == b.node && a.owner == b.owner && a.font_id == b.font_id && a.color == b.color
        && a.decoration == b.decoration && (a.rect.right() - b.rect.x).abs() < 0.01
        && a.rect.y == b.rect.y && a.rect.height == b.rect.height
}

/// The line items of one fragment line, in document coordinates.
pub(super) fn line_items(line_items: Vec<FragItem>, shaping: Option<&LineShaping>, projection: Option<&ProjectedLine>,
    map: &[usize], block: usize, at: Point) -> Vec<LineItem> {
    let mode = projection.map(|p| p.mode);
    let mut out = Vec::with_capacity(line_items.len());
    let mut group: Option<Group> = None;
    // The line's marker records in line order, indexed on the first marker item.
    let mut markers: Option<MarkerCursor> = None;
    for (i, item) in line_items.into_iter().enumerate() {
        let t = match item {
            FragItem::Text(t) => t,
            FragItem::InlineBox { child, rect } => {
                out.push(LineItem::InlineBox { node: map[child], rect: shift(rect, at) });
                continue;
            }
            FragItem::Atomic { child } => {
                finish(group.take(), &mut out, mode);
                out.push(LineItem::Atomic { node: map[child] });
                continue;
            }
        };
        let source = match shaping {
            Some(s) if t.logical_idx == u32::MAX => markers.get_or_insert_with(|| MarkerCursor::new(&s.markers)).take(&t.text),
            Some(s) => s.source_of(&t),
            None => None,
        };
        let (idx, rtl) = (t.logical_idx & !PARA_RTL_BIT, t.rtl_visual);
        let owner = t.owner.map_or(block, |o| map[o]);
        let mut frag = text_fragment(t, owner, at, projection, i);
        let Some(source) = source else {
            finish(group.take(), &mut out, mode);
            // A right-to-left run cut past recovery still hands paint logical text, which a
            // shaping backend orders itself.
            if rtl && frag.text.chars().any(shapes_cursively) {
                let logical = crate::bidi::reverse_and_mirror_rtl(&frag.text);
                if logical != frag.text {
                    frag.shaping_text = Some(Arc::from(logical));
                }
            }
            out.push(LineItem::Text(frag));
            continue;
        };
        if let Some(g) = group.as_mut() {
            // Right to left on a horizontal line, the next visual unit of a source run is the
            // previous logical one. The two may close a lam-alef between them, but the merged
            // group keeps no side of a pair whose other side another run holds: that pair's group
            // is its own bases and marks only, never an unrelated letter of either run.
            let closes = source.ligature_after == g.ligature_before && source.ligature_before.is_none() && g.ligature_after.is_none();
            if mode.is_none() && rtl && g.rtl && g.first_idx == idx.wrapping_add(1) && closes {
                if let LineItem::Text(prev) = &mut out[g.out] {
                    if continues(prev, &frag) {
                        prev.text.push_str(&frag.text);
                        prev.rect.width = frag.rect.right() - prev.rect.x;
                        prev.natural_horizontal_advance += frag.natural_horizontal_advance;
                        g.first_idx = idx;
                        g.join(source, true);
                        continue;
                    }
                }
            }
            // A lam-alef split between runs: the group draws the pair, and this run inks nothing.
            let lam = source.ligature_after.is_some() && source.ligature_after == g.ligature_before;
            if lam || (source.ligature_before.is_some() && source.ligature_before == g.ligature_after) {
                g.join(source, lam);
                g.continuations.push(out.len());
                out.push(LineItem::Text(TextFragment { shaping_text: Some(Arc::from("")), ..frag }));
                continue;
            }
        }
        finish(group.take(), &mut out, mode);
        group = Some(Group::new(out.len(), idx, rtl, source));
        out.push(LineItem::Text(frag));
    }
    finish(group, &mut out, mode);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_records_go_in_line_order_and_equal_markers_share_one_record() {
        let beh = "\u{0628}";
        let rec = |before, after| ShapingSource { logical: Arc::from(beh), before, after, ligature_before: None, ligature_after: None };
        // A projected marker of 1000 behs: the k-th cell takes the k-th record, one step each.
        let n = 1000;
        let markers: Vec<(String, ShapingSource)> = (0..n).map(|i| (beh.to_owned(), rec(i > 0, i + 1 < n))).collect();
        let mut cursor = MarkerCursor::new(&markers);
        for i in 0..n {
            let s = cursor.take(beh).expect("a record");
            assert_eq!((s.before, s.after), (i > 0, i + 1 < n), "cluster {i}");
            assert_eq!(cursor.next, i + 1, "the cursor moves one record per cell");
        }
        assert!(cursor.take("A").is_none(), "a cluster without a record has none");
        // A horizontal line keeps one record per distinct marker text: both equal markers take it.
        let one = [("\u{2026}".to_owned(), rec(false, false))];
        let mut cursor = MarkerCursor::new(&one);
        assert!(cursor.take("\u{2026}").is_some() && cursor.take("\u{2026}").is_some(), "left and right markers");
    }

    #[test]
    fn a_cut_keeps_the_joins_of_each_side_it_falls_on() {
        let word = "\u{0628}".repeat(4);
        let source = ShapingSource { logical: Arc::from(word.as_str()), before: false, after: true, ligature_before: None, ligature_after: None };
        // A right-to-left run shows its logical clusters in reverse: visual bytes 2..6 are the
        // logical middle, the first visual cluster the logical last, the last the logical first.
        let middle = cut(&source, logical_range(&word, 2..6, true).unwrap());
        assert_eq!((&*middle.logical, middle.before, middle.after), ("\u{0628}\u{0628}", true, true), "interior survivor");
        let last = cut(&source, logical_range(&word, 0..2, true).unwrap());
        assert_eq!((&*last.logical, last.before, last.after), ("\u{0628}", true, true), "the logical end keeps the unit's outside join");
        let first = cut(&source, logical_range(&word, 6..8, true).unwrap());
        assert_eq!((&*first.logical, first.before, first.after), ("\u{0628}", false, true), "the logical start");
        assert_eq!(logical_range(&word, 0..6, false), Some(0..6), "left to right keeps visual order");
        assert_eq!(logical_range(&word, 1..6, true), None, "a cut inside a cluster has no logical range");
    }

    #[test]
    fn text_overflow_cuts_of_repeating_text_record_the_slice_their_edges_kept() {
        // Six behs, 6px each to the fixed measurer, shown right to left from x = 0. Each case keeps
        // two of them, which match the visual text at every even offset; only the edges the cut
        // moved tell which two.
        let word = "\u{0628}".repeat(6);
        let mut measurer = makepad_web_types::FixedTextMeasurer;
        let mut ctx = Ctx { measurer: &mut measurer, viewport: Size::ZERO, clamp: Default::default(), orthogonal_limit: None, frame: None, counter: Default::default(), fonts: Default::default(), named_scopes: Default::default() };
        let font_id = ctx.fonts.intern(&makepad_web_types::FontSpec { families: makepad_web_types::FontSpec::families_from_strs(&[]), size_px: 10.0, weight: 400, italic: false,
            letter_spacing: 0.0, word_spacing: 0.0 });
        let style = makepad_web_css::ComputedStyle::default();
        let kept = |ctx: &mut Ctx, x: f32| {
            let source = ShapingSource { logical: Arc::from(word.as_str()), before: false, after: false, ligature_before: None, ligature_after: None };
            let mut shaping = LineShaping::new(vec![(0, source)]);
            let before = vec![(0, word.clone(), Rect::new(0.0, 0.0, 36.0, 10.0))];
            let items = [FragItem::Text(FragText { node: None, owner: None, rect: Rect::new(x, 0.0, 12.0, 10.0), text: "\u{0628}".repeat(2),
                font_id, color: Color::default(), decoration: Default::default(), logical_idx: PARA_RTL_BIT, rtl_visual: true, combined: false, trimmed: false })];
            rerecord_cuts(ctx, &mut shaping, &before, &items, &style, true);
            let s = &shaping.unwrap().runs[0].1;
            (s.logical.len(), s.before, s.after)
        };
        // Visual start kept (right edge cut): the logical end, joined before. Visual end kept (left
        // edge cut): the logical start, joined after. Both edges cut 12px in: the middle, joined on both sides.
        assert_eq!(kept(&mut ctx, 0.0), (4, true, false), "right cut");
        assert_eq!(kept(&mut ctx, 24.0), (4, false, true), "left cut");
        assert_eq!(kept(&mut ctx, 12.0), (4, true, true), "interior survivor");
    }
}
