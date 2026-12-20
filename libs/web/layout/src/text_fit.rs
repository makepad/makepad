//! CSS Text 5 `text-fit`: scales the font size of finished lines so their text fills
//! (`grow`) or fits (`shrink`) the line box. Line breaks are kept from the unscaled
//! layout; each line's text runs, inline-box fragments, atomics and line metrics are
//! rescaled in place.
//!
//! Only text scales: inline-box borders, padding and margins, atomic inlines, fixed
//! `letter-spacing` / `word-spacing` lengths and fixed `line-height` lengths keep their
//! used values, while percentage spacing and `normal` / `<number>` line heights follow
//! the scaled font size. A line with no scalable text (a blank line, or one holding
//! only atomics) does not constrain the `consistent` factor.
//!
//! Cost: one pass over each line's items plus two text measurements per text run to
//! find the scale factor and one to apply it, `O(total items)`.
#![forbid(unsafe_code)]

use crate::bfc::{Ctx, Inner, EPS};
use crate::box_tree::BoxNode;
use crate::ifc::Align;
use crate::paintable::{FragItem, FragLine};
use makepad_web_css::{ComputedStyle, Direction, InheritedStyle, LineHeight, PropId, VerticalAlign};
use makepad_web_types::{FontSpec, Rect};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TextFitMode {
    Grow,
    Shrink,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TextFitScope {
    /// One factor for every line: the smallest per-line factor.
    Consistent,
    /// Each line on its own, except a paragraph's last line (like `justify`).
    PerLine,
    /// Each line on its own, the last line of a paragraph included.
    PerLineAll,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TextFitSpec {
    pub mode: TextFitMode,
    pub scope: TextFitScope,
    /// The `<percentage>` bound: the largest `grow` or smallest `shrink` factor.
    pub limit_scale: Option<f32>,
}

/// The used `text-fit` of a block container (computed form `grow per-line 300%`).
pub(crate) fn parse_text_fit(inh: &InheritedStyle) -> Option<TextFitSpec> {
    let v = inh.ext.as_deref()?.extra(PropId::TextFit)?;
    let mut words = v.split_ascii_whitespace();
    let mode = match words.next()? {
        "grow" => TextFitMode::Grow,
        "shrink" => TextFitMode::Shrink,
        _ => return None,
    };
    let mut spec = TextFitSpec { mode, scope: TextFitScope::Consistent, limit_scale: None };
    for w in words {
        match w {
            "consistent" => spec.scope = TextFitScope::Consistent,
            "per-line" => spec.scope = TextFitScope::PerLine,
            "per-line-all" => spec.scope = TextFitScope::PerLineAll,
            _ => {
                let pct: f32 = w.strip_suffix('%')?.parse().ok()?;
                spec.limit_scale = (pct > 0.0).then_some(pct / 100.0);
            }
        }
    }
    Some(spec)
}

impl TextFitSpec {
    /// Clamps a raw fill factor by the mode and the optional limit.
    pub(crate) fn clamp(&self, raw: f32) -> f32 {
        match self.mode {
            TextFitMode::Grow => {
                let s = raw.max(1.0);
                self.limit_scale.map_or(s, |l| s.min(l.max(1.0)))
            }
            TextFitMode::Shrink => {
                let s = raw.min(1.0);
                self.limit_scale.map_or(s, |l| s.max(l.min(1.0)))
            }
        }
    }
}

/// `font` with its size scaled by `s`: percentage spacing scales with it, fixed spacing
/// does not.
fn scaled_spec(font: &FontSpec, style: &ComputedStyle, s: f32) -> FontSpec {
    let inh = &style.inherited;
    let size = font.size_px * s;
    let rescale = |lp: Option<&makepad_web_css::LengthPercentage>, used: f32| {
        lp.map_or(used, |lp| used + lp.resolve(size) - lp.resolve(font.size_px))
    };
    let ext = inh.ext.as_deref();
    FontSpec {
        families: font.families.clone(),
        size_px: size,
        weight: font.weight,
        italic: font.italic,
        letter_spacing: rescale(ext.and_then(|e| e.letter_spacing_lp.as_ref()), font.letter_spacing),
        word_spacing: rescale(ext.and_then(|e| e.word_spacing_lp.as_ref()), font.word_spacing),
    }
}

/// Ascent, descent and the half-leading-extended `above` / `below` of `font` at scale `s`
/// under `style`'s `line-height`.
fn scaled_metrics(ctx: &mut Ctx, font: &FontSpec, style: &ComputedStyle, s: f32) -> (f32, f32, f32, f32) {
    let spec = scaled_spec(font, style, s);
    let m = ctx.measurer.font_metrics(&spec);
    let line = match style.inherited.line_height {
        LineHeight::Normal => m.line_height,
        LineHeight::Number(n) => n * style.inherited.font_size * s,
        LineHeight::Px(v) => v,
    };
    let half = (line - (m.ascent + m.descent)) / 2.0;
    (m.ascent, m.descent, m.ascent + half, m.descent + half)
}

/// A stretch `x0..x1` of a line that scales: a text run, or the gap between two adjacent
/// runs (autospace, justification). `slope` is its width change per unit of scale;
/// `delta` its width change at the chosen scale.
struct Run { x0: f32, x1: f32, slope: f32, delta: f32 }

/// Maps an old x on a line to its x after the runs widened by their `delta`s.
fn map_x(runs: &[Run], x: f32) -> f32 {
    let mut out = x;
    for r in runs {
        if x >= r.x1 - EPS {
            out += r.delta;
        } else if x > r.x0 + EPS && r.x1 - r.x0 > EPS {
            out += r.delta * (x - r.x0) / (r.x1 - r.x0);
        }
    }
    out
}

fn owner_style<'s>(inner: &'s Inner<'_>, b: &'s BoxNode<'_>, owner: Option<usize>) -> &'s ComputedStyle {
    owner.and_then(|c| inner.children.get(c)).map_or(&b.style, |f| &f.style)
}

/// The horizontal extent of a line item.
fn item_span(inner: &Inner<'_>, item: &FragItem) -> Option<(f32, f32)> {
    match item {
        FragItem::Text(t) => Some((t.rect.x, t.rect.right())),
        FragItem::InlineBox { rect, .. } => Some((rect.x, rect.right())),
        FragItem::Atomic { child } => inner.children.get(*child).map(|f| {
            let x = f.pos.x - f.margin.left;
            (x, x + f.size.width + f.margin.horizontal())
        }),
    }
}

/// The trimmed half-em scales with the font, unlike fixed tracking.
fn advance_change(ctx: &mut Ctx, t: &crate::paintable::FragText, font: &FontSpec, scaled: &FontSpec) -> f32 {
    let trim = if t.trimmed { (scaled.size_px - font.size_px) * 0.5 } else { 0.0 };
    ctx.measurer.measure_width(scaled, &t.text) - ctx.measurer.measure_width(font, &t.text) - trim
}

/// The scalable stretches of a line, sorted by x, with each text run's slope measured.
fn line_runs(ctx: &mut Ctx, b: &BoxNode<'_>, inner: &Inner<'_>, line: &FragLine) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for item in &line.items {
        let FragItem::Text(t) = item else { continue };
        if t.text.is_empty() || t.rect.width <= EPS {
            continue;
        }
        let style = owner_style(inner, b, t.owner);
        let font = ctx.fonts.arc(t.font_id);
        let slope = advance_change(ctx, t, &font, &scaled_spec(&font, style, 2.0)).max(0.0);
        runs.push(Run { x0: t.rect.x, x1: t.rect.right(), slope, delta: 0.0 });
    }
    runs.sort_by(|a, c| a.x0.total_cmp(&c.x0));
    let mut gaps = Vec::new();
    for w in runs.windows(2) {
        let (a, c) = (w[0].x1, w[1].x0);
        if c - a > EPS && !line.items.iter().filter(|it| !matches!(it, FragItem::Text(_))).any(|it| {
            item_span(inner, it).is_some_and(|(l, r)| r > a + EPS && l < c - EPS)
        }) {
            gaps.push(Run { x0: a, x1: c, slope: c - a, delta: 0.0 });
        }
    }
    runs.extend(gaps);
    runs.sort_by(|a, c| a.x0.total_cmp(&c.x0));
    runs
}

/// The extent of every item on a line.
fn line_extent(inner: &Inner<'_>, line: &FragLine) -> Option<(f32, f32)> {
    line.items.iter().filter_map(|it| item_span(inner, it)).reduce(|(l, r), (a, c)| (l.min(a), r.max(c)))
}

fn align_factor(a: Align, ltr: bool) -> f32 {
    match a {
        Align::Left => 0.0,
        Align::Right => 1.0,
        Align::Center => 0.5,
        Align::Justify => if ltr { 0.0 } else { 1.0 },
    }
}

/// Old and new rects of the inline-box fragments on the scaled or moved lines.
type BoxMoves = Vec<(usize, Rect, Rect)>;

/// Applies `text-fit` to the finished lines of `b`'s inline formatting context.
/// `para_lines` counts the lines of each forced-break-delimited paragraph.
pub(crate) fn apply_text_fit(ctx: &mut Ctx, b: &BoxNode<'_>, inner: &mut Inner<'_>, para_lines: &[usize],
    spec: TextFitSpec) {
    let n = inner.lines.len();
    if n == 0 {
        return;
    }
    // A paragraph's last line: the last line before a forced break or of the block.
    let mut para_end = vec![false; n];
    let mut acc = 0usize;
    for &c in para_lines {
        acc += c;
        if acc > 0 && acc <= n {
            para_end[acc - 1] = true;
        }
    }
    para_end[n - 1] = true;

    // Pass 1: the factor each line asks for (`None` when nothing on it scales).
    let ltr = b.style.inherited.direction == Direction::Ltr;
    let mut all_runs: Vec<Vec<Run>> = Vec::with_capacity(n);
    let mut raw: Vec<Option<f32>> = Vec::with_capacity(n);
    for li in 0..n {
        let line = &inner.lines[li];
        let runs = line_runs(ctx, b, inner, line);
        let slope: f32 = runs.iter().map(|r| r.slope).sum();
        raw.push(match line_extent(inner, line) {
            Some((l, r)) if slope > EPS => Some((1.0 + (line.avail - (r - l)) / slope).max(0.01)),
            _ => None,
        });
        all_runs.push(runs);
    }
    let consistent = raw.iter().flatten().copied().reduce(f32::min).map(|s| spec.clamp(s));
    let (regular, last) = crate::text_hang::line_alignments(&b.style, ltr);
    // Pass 2: scale each line and restack the lines below it.
    let mut dy = 0.0;
    let mut moves = BoxMoves::new();
    for (li, runs) in all_runs.into_iter().enumerate() {
        let s = match spec.scope {
            TextFitScope::Consistent => consistent.unwrap_or(1.0),
            TextFitScope::PerLine if para_end[li] => 1.0,
            TextFitScope::PerLine | TextFitScope::PerLineAll => raw[li].map_or(1.0, |r| spec.clamp(r)),
        };
        if (s - 1.0).abs() <= 1e-4 {
            shift_line(inner, li, dy, &mut moves);
            continue;
        }
        let factor = align_factor(if para_end[li] { last } else { regular }, ltr);
        dy += scale_line(ctx, b, inner, li, runs, (s, factor, dy), &mut moves);
    }
    inner.height += dy;
    if let Some(l) = inner.lines.first() {
        inner.first_baseline = Some(l.baseline);
    }
    if let Some(l) = inner.lines.last() {
        inner.last_baseline = Some(l.baseline);
    }
    refit_inline_boxes(inner, &moves);
}

/// Moves a line and everything on it down by `dy`.
fn shift_line(inner: &mut Inner<'_>, li: usize, dy: f32, moves: &mut BoxMoves) {
    let Inner { lines, children, .. } = inner;
    let line = &mut lines[li];
    line.rect.y += dy;
    line.baseline += dy;
    for item in &mut line.items {
        match item {
            _ if dy == 0.0 => {
                if let FragItem::InlineBox { child, rect } = item {
                    moves.push((*child, *rect, *rect));
                }
            }
            FragItem::Text(t) => t.rect.y += dy,
            FragItem::InlineBox { child, rect } => {
                let old = *rect;
                rect.y += dy;
                moves.push((*child, old, *rect));
            }
            FragItem::Atomic { child } => {
                if let Some(f) = children.get_mut(*child) {
                    f.pos.y += dy;
                }
            }
        }
    }
}

/// Scaled vertical placement of a text run or inline box: the scaled spec, its scaled
/// ascent and descent, its scaled baseline shift, and (inline boxes) the border and
/// padding above and below its content area.
struct VPlace {
    idx: usize,
    spec: FontSpec,
    ascent: f32,
    descent: f32,
    shift: f32,
    edges: (f32, f32),
}

/// Scales line `li` by `s`, aligns it by `factor` and moves it down by `dy`;
/// returns the change in its height.
fn scale_line(ctx: &mut Ctx, b: &BoxNode<'_>, inner: &mut Inner<'_>, li: usize, mut runs: Vec<Run>,
    (s, factor, dy): (f32, f32, f32), moves: &mut BoxMoves) -> f32 {
    for r in &mut runs {
        r.delta = r.slope * (s - 1.0);
    }
    let (old_baseline, old_y, old_h) = {
        let l = &inner.lines[li];
        (l.baseline, l.rect.y, l.rect.height)
    };
    // The line's height: the scaled strut, every scaled text run and inline box, and
    // the unscaled atomics around the old baseline.
    let strut_id = ctx.fonts.intern_style(&b.style);
    let strut_font = ctx.fonts.arc(strut_id);
    let (strut_ascent, strut_descent, sa, sb) = scaled_metrics(ctx, &strut_font, &b.style, s);
    let (mut up, mut down) = (sa, sb);
    let mut places: Vec<VPlace> = Vec::new();
    for (idx, item) in inner.lines[li].items.iter().enumerate() {
        let (style, font, y, edges) = match item {
            FragItem::Text(t) => (owner_style(inner, b, t.owner), ctx.fonts.arc(t.font_id), t.rect.y, (0.0, 0.0)),
            FragItem::InlineBox { child, rect } => {
                let Some(f) = inner.children.get(*child) else { continue };
                let id = ctx.fonts.intern_style(&f.style);
                let font = ctx.fonts.arc(id);
                let m = ctx.measurer.font_metrics(&font);
                let top = f.border.top + f.padding.top;
                (&*f.style, font, rect.y + top, (top, rect.height - top - m.ascent - m.descent))
            }
            FragItem::Atomic { child } => {
                if let Some(f) = inner.children.get(*child) {
                    let top = f.pos.y - f.margin.top;
                    up = up.max(old_baseline - top);
                    down = down.max(top + f.size.height + f.margin.vertical() - old_baseline);
                }
                continue;
            }
        };
        let old_ascent = ctx.measurer.font_metrics(&font).ascent;
        let (ascent, descent, above, below) = scaled_metrics(ctx, &font, style, s);
        let shift = scaled_shift(style, y + old_ascent - old_baseline, s);
        up = up.max(above - shift);
        down = down.max(below + shift);
        if let FragItem::Text(t) = item {
            if !matches!(b.kind, crate::box_tree::BoxKind::RubyLevel(..)) {
                if let Some((over, under)) = crate::ruby::emphasis_extents(style, &t.text, font.size_px * s, ascent, descent) {
                    up = up.max(over - shift - (sb - strut_descent).max(0.));
                    down = down.max(under + shift - (sa - strut_ascent).max(0.));
                }
            }
        }
        if let (FragItem::Text(t), Some(r)) = (item, runs.iter_mut().find(|r| {
            matches!(item, FragItem::Text(t) if (r.x0 - t.rect.x).abs() <= EPS && (r.x1 - t.rect.right()).abs() <= EPS)
        })) {
            // Measured, not extrapolated.
            let spec = scaled_spec(&font, style, s);
            r.delta = advance_change(ctx, t, &font, &spec);
        }
        places.push(VPlace { idx, spec: scaled_spec(&font, style, s), ascent, descent, shift, edges });
    }
    let (cl, cr) = line_extent(inner, &inner.lines[li]).unwrap_or((0.0, 0.0));
    let new_w = map_x(&runs, cr) - map_x(&runs, cl);
    let (lx, avail) = (inner.lines[li].rect.x, inner.lines[li].avail);
    let ltr = b.style.inherited.direction == Direction::Ltr;
    let start = if avail - (cr - cl) >= -EPS {
        cl + factor * ((cr - cl) - new_w)
    } else if avail >= new_w {
        lx + factor * (avail - new_w)
    } else {
        // Still overflowing: past the end edge, as an unscaled line would (`ifc_line`).
        lx + if ltr { 0.0 } else { avail - new_w }
    };
    let dx = start - map_x(&runs, cl);
    let mx = |x: f32| map_x(&runs, x) + dx;
    let new_h = up + down;
    let new_top = old_y + dy;
    let new_baseline = new_top + up;
    let Inner { lines, children, .. } = inner;
    let line = &mut lines[li];
    for p in places {
        match &mut line.items[p.idx] {
            FragItem::Text(t) => {
                let (x0, x1) = (mx(t.rect.x), mx(t.rect.right()));
                t.font_id = ctx.fonts.intern(&p.spec);
                t.rect = Rect::new(x0, new_baseline + p.shift - p.ascent, x1 - x0, p.ascent + p.descent);
            }
            FragItem::InlineBox { child, rect } => {
                let old = *rect;
                let (x0, x1) = (mx(rect.x), mx(rect.right()));
                let (top, bottom) = p.edges;
                *rect = Rect::new(x0, new_baseline + p.shift - p.ascent - top, x1 - x0,
                    p.ascent + p.descent + top + bottom);
                moves.push((*child, old, *rect));
            }
            FragItem::Atomic { .. } => {}
        }
    }
    for item in &line.items {
        if let FragItem::Atomic { child } = item {
            if let Some(f) = children.get_mut(*child) {
                f.pos.x = mx(f.pos.x - f.margin.left) + f.margin.left;
                f.pos.y += new_baseline - old_baseline;
            }
        }
    }
    line.rect = Rect::new(line.rect.x, new_top, line.rect.width.max(new_w), new_h);
    line.baseline = new_baseline;
    new_h - old_h
}

/// A baseline shift scaled with the font, unless set by a fixed `vertical-align` length.
fn scaled_shift(style: &ComputedStyle, shift: f32, s: f32) -> f32 {
    match style.box_style.misc.vertical_align {
        VerticalAlign::Length(_) => shift,
        _ => shift * s,
    }
}

fn same_rect(a: Rect, b: Rect) -> bool {
    (a.x - b.x).abs() <= EPS && (a.y - b.y).abs() <= EPS
        && (a.width - b.width).abs() <= EPS && (a.height - b.height).abs() <= EPS
}

/// Re-derives each inline-box fragment's bounds from its moved line fragments: a
/// fragment that is one line piece takes that piece's new rect, and a box spanning
/// several pieces the union of all its pieces (matched by node).
fn refit_inline_boxes(inner: &mut Inner<'_>, moves: &BoxMoves) {
    if moves.is_empty() {
        return;
    }
    let mut seen: Vec<usize> = Vec::new();
    for &(child, ..) in moves {
        if seen.contains(&child) {
            continue;
        }
        seen.push(child);
        let Some(f) = inner.children.get(child) else { continue };
        let bounds = Rect::new(f.pos.x, f.pos.y, f.size.width, f.size.height);
        if f.size.width <= 0.0 && f.size.height <= 0.0 {
            continue;
        }
        let new = if let Some(&(_, _, n)) = moves.iter().find(|m| m.0 == child && same_rect(m.1, bounds)) {
            n
        } else {
            let id = f.id;
            let mut u: Option<Rect> = None;
            for &(c, _, n) in moves {
                let same = c == child || (id.is_some() && inner.children.get(c).is_some_and(|g| g.id == id));
                if same {
                    u = Some(crate::ifc_wrap::union_opt(u, n));
                }
            }
            let Some(u) = u else { continue };
            u
        };
        let f = &mut inner.children[child];
        f.pos = makepad_web_types::Point::new(new.x, new.y);
        f.size = makepad_web_types::Size::new(new.width, new.height);
    }
}
