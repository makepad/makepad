//! Continuous interpolation primitives for extended CSS animation properties
//! (`filter`, `backdrop-filter`, `background-position`/`size`, `clip`,
//! `clip-path`, `aspect-ratio`, `grid-template-*`, `box-shadow`, `transform`).
#![forbid(unsafe_code)]

#[path = "anim_interp_fx.rs"]
mod interp_fx;
pub(crate) use interp_fx::*;

use makepad_web_css::layout_props::{AspectRatio, TrackBreadth, TrackEntry, TrackRepeat, TrackSize};
use makepad_web_css::{
    BoxShadow, BoxStyle, CalcNode, ClipPath, LengthPercentage, ShapeRadius,
};
use makepad_web_types::Color;
use std::sync::Arc;

pub(crate) fn lerp(a: f32, b: f32, p: f32) -> f32 {
    let p = f64::from(p);
    let v = if p == 0.0 { f64::from(a) }
        else if p == 1.0 { f64::from(b) }
        else { f64::from(a) * (1.0 - p) + f64::from(b) * p };
    if v.is_nan() { 0.0 } else { v.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32 }
}

pub(crate) fn positive(a: f32, b: f32, p: f32) -> f32 {
    lerp(a, b, p).max(0.0)
}

pub(crate) fn mix_color(a: Color, b: Color, p: f32) -> Color {
    let alpha = lerp(a.a as f32, b.a as f32, p).clamp(0.0, 255.0);
    if alpha <= 0.0 {
        return Color::TRANSPARENT;
    }
    let ch = |x: u8, y: u8| {
        (lerp(f32::from(x) * f32::from(a.a), f32::from(y) * f32::from(b.a), p) / alpha)
            .clamp(0.0, 255.0)
            .round() as u8
    };
    Color::rgba(ch(a.r, b.r), ch(a.g, b.g), ch(a.b, b.b), alpha.round() as u8)
}

pub(crate) fn add_color(a: Color, b: Color) -> Color {
    let a1 = f32::from(a.a) / 255.0;
    let a2 = f32::from(b.a) / 255.0;
    let alpha = (a1 + a2).clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return Color::TRANSPARENT;
    }
    let ch = |x: u8, y: u8| {
        ((f32::from(x) * a1 + f32::from(y) * a2) / alpha).clamp(0.0, 255.0).round() as u8
    };
    Color::rgba(ch(a.r, b.r), ch(a.g, b.g), ch(a.b, b.b), (alpha * 255.0).round() as u8)
}

fn to_calc(v: &LengthPercentage) -> CalcNode {
    match v {
        LengthPercentage::Px(px) => CalcNode::Value { px: *px, percent: 0.0 },
        LengthPercentage::Percent(percent) => CalcNode::Value { px: 0.0, percent: *percent },
        LengthPercentage::Calc(c) => (**c).clone(),
    }
}

/// CSS interpolation and addition pair up the same components. Discrete
/// components switch at the midpoint, or take the keyframe for addition.
#[derive(Clone, Copy)]
pub(crate) enum Blend {
    Mix(f32),
    Add,
}

impl Blend {
    fn number(self, a: f32, b: f32) -> f32 {
        match self {
            Self::Mix(p) => lerp(a, b, p),
            Self::Add => a + b,
        }
    }

    pub(crate) fn pick<T>(self, a: T, b: T) -> T {
        if matches!(self, Self::Mix(p) if p < 0.5) { a } else { b }
    }

    fn length(self, a: &LengthPercentage, b: &LengthPercentage, nonnegative: bool) -> LengthPercentage {
        use LengthPercentage::*;
        let clamp = |v: f32| if nonnegative { v.max(0.0) } else { v };
        match (a, b) {
            (Px(x), Px(y)) => return Px(clamp(self.number(*x, *y))),
            (Percent(x), Percent(y)) => return Percent(clamp(self.number(*x, *y))),
            _ => {}
        }
        let sum = match (to_calc(a), to_calc(b)) {
            (CalcNode::Value { px: x, percent: u }, CalcNode::Value { px: y, percent: v }) => {
                let (px, percent) = (self.number(x, y), self.number(u, v));
                if matches!(self, Self::Add) && percent == 0.0 { return Px(clamp(px)); }
                if px == 0.0 { return Percent(clamp(percent)); }
                let value = CalcNode::Value { px, percent };
                if !nonnegative || (px >= 0.0 && percent >= 0.0) {
                    return Calc(Arc::new(value));
                }
                value
            }
            (ca, cb) => CalcNode::Sum(match self {
                Self::Add => vec![ca, cb],
                Self::Mix(p) => vec![CalcNode::Scale(Box::new(ca), 1.0 - p), CalcNode::Scale(Box::new(cb), p)],
            }),
        };
        Calc(Arc::new(if nonnegative {
            CalcNode::Max(vec![sum, CalcNode::Value { px: 0.0, percent: 0.0 }])
        } else {
            sum
        }))
    }
}

pub(crate) fn mix_lp(a: &LengthPercentage, b: &LengthPercentage, p: f32, nonnegative: bool) -> LengthPercentage {
    Blend::Mix(p).length(a, b, nonnegative)
}

pub(crate) fn add_lp(a: &LengthPercentage, b: &LengthPercentage, nonnegative: bool) -> LengthPercentage {
    Blend::Add.length(a, b, nonnegative)
}

/// Combines corner `i` of `a` and `b` into `out` with `f`, one radius axis at a time: each
/// corner is a horizontal and a vertical radius (CSS Backgrounds 3 §5.1).
pub(crate) fn combine_corner(
    i: usize, a: &BoxStyle, b: &BoxStyle, out: &mut BoxStyle, f: impl Fn(&LengthPercentage, &LengthPercentage) -> LengthPercentage,
) {
    fn radii(s: &BoxStyle, i: usize) -> [&LengthPercentage; 2] {
        let h = &s.paint.border_radius[i];
        [h, s.ext.as_deref().and_then(|e| e.border_radius_v.as_ref()).map_or(h, |v| &v[i])]
    }
    let ([ah, av], [bh, bv]) = (radii(a, i), radii(b, i));
    let (h, v) = (f(ah, bh), f(av, bv));
    match out.ext.as_deref_mut().and_then(|e| e.border_radius_v.as_mut()) {
        Some(vertical) => vertical[i] = v,
        None if v != h => {
            let mut vertical = out.paint.border_radius.clone();
            vertical[i] = v;
            out.ext.get_or_insert_with(Default::default).border_radius_v = Some(vertical);
        }
        None => {}
    }
    out.paint_mut().border_radius[i] = h;
}

pub(crate) fn clip_path_interpolable(a: &ClipPath, b: &ClipPath) -> bool {
    match (a, b) {
        (ClipPath::Inset { .. }, ClipPath::Inset { .. }) => true,
        (ClipPath::Circle { r: ShapeRadius::Length(_), .. }, ClipPath::Circle { r: ShapeRadius::Length(_), .. }) => true,
        (
            ClipPath::Ellipse { rx: ShapeRadius::Length(_), ry: ShapeRadius::Length(_), .. },
            ClipPath::Ellipse { rx: ShapeRadius::Length(_), ry: ShapeRadius::Length(_), .. },
        ) => true,
        (ClipPath::Polygon { even_odd: e1, points: p1 }, ClipPath::Polygon { even_odd: e2, points: p2 }) => {
            e1 == e2 && p1.len() == p2.len()
        }
        _ => false,
    }
}

impl Blend {
    pub(crate) fn basic_shape(self, a: &ClipPath, b: &ClipPath) -> ClipPath {
        match (a, b) {
            (ClipPath::Inset { edges: e1, radii: r1 }, ClipPath::Inset { edges: e2, radii: r2 }) => ClipPath::Inset {
                edges: makepad_web_css::Edges {
                    top: self.length(&e1.top, &e2.top, false),
                    right: self.length(&e1.right, &e2.right, false),
                    bottom: self.length(&e1.bottom, &e2.bottom, false),
                    left: self.length(&e1.left, &e2.left, false),
                },
                radii: std::array::from_fn(|i| self.length(&r1[i], &r2[i], true)),
            },
            (
                ClipPath::Circle { r: ShapeRadius::Length(r1), at: a1 },
                ClipPath::Circle { r: ShapeRadius::Length(r2), at: a2 },
            ) => ClipPath::Circle { r: ShapeRadius::Length(self.length(r1, r2, true)), at: self.position(a1, a2) },
            (
                ClipPath::Ellipse { rx: ShapeRadius::Length(rx1), ry: ShapeRadius::Length(ry1), at: a1 },
                ClipPath::Ellipse { rx: ShapeRadius::Length(rx2), ry: ShapeRadius::Length(ry2), at: a2 },
            ) => ClipPath::Ellipse {
                rx: ShapeRadius::Length(self.length(rx1, rx2, true)),
                ry: ShapeRadius::Length(self.length(ry1, ry2, true)),
                at: self.position(a1, a2),
            },
            (ClipPath::Polygon { even_odd: e1, points: p1 }, ClipPath::Polygon { even_odd: e2, points: p2 })
                if e1 == e2 && p1.len() == p2.len() =>
            {
                ClipPath::Polygon {
                    even_odd: *e1,
                    points: p1.iter().zip(p2.iter()).map(|((x1, y1), (x2, y2))| (self.length(x1, x2, false), self.length(y1, y2, false))).collect(),
                }
            }
            _ => self.pick(a, b).clone(),
        }
    }
}

pub(crate) fn aspect_ratio_interpolable(a: AspectRatio, b: AspectRatio) -> bool {
    if a.auto != b.auto {
        return false;
    }
    match (a.ratio, b.ratio) {
        (Some((w1, h1)), Some((w2, h2))) => {
            let (r1, r2) = (w1 / h1, w2 / h2);
            r1.is_finite() && r1 > 0.0 && r2.is_finite() && r2 > 0.0
        }
        _ => false,
    }
}

pub(crate) fn mix_aspect_ratio(a: AspectRatio, b: AspectRatio, p: f32) -> AspectRatio {
    if !aspect_ratio_interpolable(a, b) {
        return if p < 0.5 { a } else { b };
    }
    let ((w1, h1), (w2, h2)) = (a.ratio.unwrap(), b.ratio.unwrap());
    let (r1, r2) = (f64::from(w1) / f64::from(h1), f64::from(w2) / f64::from(h2));
    let log_r = r1.ln() * (1.0 - f64::from(p)) + r2.ln() * f64::from(p);
    let r = (log_r.exp() as f32).max(1e-6);
    AspectRatio { auto: a.auto, ratio: Some((r, 1.0)) }
}

pub(crate) fn grid_tracks_interpolable(a: &[TrackEntry], b: &[TrackEntry]) -> bool {
    let tracks = |t: &&TrackEntry| !matches!(t, TrackEntry::LineNames(_));
    let (mut a, mut b) = (a.iter().filter(tracks), b.iter().filter(tracks));
    let mut matched = false;
    loop {
        match (a.next(), b.next()) {
            (Some(TrackEntry::Size(_)), Some(TrackEntry::Size(_))) => {}
            (Some(TrackEntry::Repeat(TrackRepeat::Count(n), x)),
             Some(TrackEntry::Repeat(TrackRepeat::Count(m), y))) if n == m && x.len() == y.len() => {}
            (None, None) => return matched,
            _ => return false,
        }
        matched = true;
    }
}

fn grid_len(entries: &[TrackEntry]) -> Option<usize> {
    let mut len = 0;
    for entry in entries {
        len += match entry {
            TrackEntry::LineNames(_) => 0,
            TrackEntry::Size(_) => 1,
            TrackEntry::Repeat(TrackRepeat::Count(n), list) => usize::from(*n) * list.len(),
            TrackEntry::Repeat(_, _) => return None,
        };
    }
    (len != 0).then_some(len)
}

fn grid_sizes(entries: &[TrackEntry], aligned: bool) -> impl Iterator<Item = &TrackSize> {
    entries.iter().flat_map(move |entry| {
        let (n, pattern) = match entry {
            TrackEntry::Size(t) => (1, std::slice::from_ref(t)),
            TrackEntry::Repeat(TrackRepeat::Count(n), ts) => (if aligned { 1 } else { *n }, ts.as_slice()),
            _ => (0, &[][..]),
        };
        (0..n).flat_map(move |_| pattern)
    })
}

impl Blend {
    fn breadth(self, a: &TrackBreadth, b: &TrackBreadth) -> TrackBreadth {
        match (a, b) {
            (TrackBreadth::Length(x), TrackBreadth::Length(y)) => TrackBreadth::Length(self.length(x, y, true)),
            (TrackBreadth::Fr(x), TrackBreadth::Fr(y)) => TrackBreadth::Fr(self.number(*x, *y).max(0.0)),
            _ => self.pick(a, b).clone(),
        }
    }

    fn track_size(self, a: &TrackSize, b: &TrackSize) -> TrackSize {
        match (a, b) {
            (TrackSize::Single(x), TrackSize::Single(y)) => TrackSize::Single(self.breadth(x, y)),
            (TrackSize::MinMax(a1, a2), TrackSize::MinMax(b1, b2)) => {
                TrackSize::MinMax(self.breadth(a1, b1), self.breadth(a2, b2))
            }
            (TrackSize::FitContent(x), TrackSize::FitContent(y)) => TrackSize::FitContent(self.length(x, y, true)),
            _ => self.pick(a, b).clone(),
        }
    }

    pub(crate) fn grid_tracks(self, a: &[TrackEntry], b: &[TrackEntry]) -> Vec<TrackEntry> {
        let template = self.pick(a, b);
        let aligned = grid_tracks_interpolable(a, b);
        if !aligned {
            if matches!(self, Self::Mix(_)) { return template.to_vec(); }
            let Some(len) = grid_len(a) else { return template.to_vec() };
            if grid_len(b) != Some(len) { return template.to_vec(); }
        }
        // Aligned repeat() groups only need one pass over the pattern.
        // Addition can cross group boundaries, so stream the tracks in
        // expanded order and retain a repeat only if all rows agree.
        let mut sizes = grid_sizes(a, aligned).zip(grid_sizes(b, aligned)).map(|(x, y)| self.track_size(x, y));
        let mut out = Vec::with_capacity(template.len());
        for entry in template {
            match entry {
                TrackEntry::Size(_) => out.push(TrackEntry::Size(sizes.next().expect("equal track counts"))),
                TrackEntry::Repeat(TrackRepeat::Count(n), ts) if *n != 0 && !ts.is_empty() => {
                    let rows = if aligned { 1 } else { usize::from(*n) };
                    let mut values = Vec::with_capacity(rows * ts.len());
                    values.extend(sizes.by_ref().take(rows * ts.len()));
                    if rows == 1 || values[ts.len()..].chunks_exact(ts.len()).all(|row| row == &values[..ts.len()]) {
                        values.truncate(ts.len());
                        out.push(TrackEntry::Repeat(TrackRepeat::Count(*n), values));
                    } else {
                        out.extend(values.into_iter().map(TrackEntry::Size));
                    }
                }
                _ => out.push(entry.clone()),
            }
        }
        out
    }
}

pub(crate) fn shadows_interpolable(a: &[BoxShadow], b: &[BoxShadow]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| x.inset == y.inset)
}

pub(crate) fn mix_shadows_padded(a: &[BoxShadow], b: &[BoxShadow], p: f32) -> Vec<BoxShadow> {
    let empty = |inset| BoxShadow { offset_x: 0.0, offset_y: 0.0, blur: 0.0, spread: 0.0, color: Color::TRANSPARENT, inset };
    let mut out = Vec::new();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or_else(|| empty(b[i].inset));
        let y = b.get(i).copied().unwrap_or_else(|| empty(a[i].inset));
        if x.inset != y.inset {
            return if p < 0.5 { a.to_vec() } else { b.to_vec() };
        }
        out.push(BoxShadow {
            offset_x: lerp(x.offset_x, y.offset_x, p),
            offset_y: lerp(x.offset_y, y.offset_y, p),
            blur: positive(x.blur, y.blur, p),
            spread: lerp(x.spread, y.spread, p),
            color: mix_color(x.color, y.color, p),
            inset: x.inset,
        });
    }
    out
}

// Computed shape coordinates keep percentages relative to the reference box until paint.
#[derive(Clone, Copy, Default)]
struct Coord {
    px: f32,
    percent: f32,
    percentage: bool,
}

impl Coord {
    fn number(px: f32) -> Self { Self { px, ..Default::default() } }

    fn parse(value: &str) -> Option<Self> {
        if let Some(value) = value.strip_suffix('%') {
            return Some(Self { percent: value.parse().ok()?, percentage: true, px: 0.0 });
        }
        if let Some(sum) = value.strip_prefix("calc(").and_then(|v| v.strip_suffix(')')) {
            let mut terms = sum.split_whitespace();
            let mut result = Self::parse(terms.next()?)?;
            while let Some(op) = terms.next() {
                let v = Self::parse(terms.next()?)?;
                let sign = match op { "+" => 1.0, "-" => -1.0, _ => return None };
                result.px += sign * v.px;
                result.percent += sign * v.percent;
                result.percentage |= v.percentage;
            }
            return Some(result);
        }
        Some(Self::number(value.strip_suffix("px")?.parse().ok()?))
    }

    fn blend(self, other: Self, op: Blend) -> Self {
        Self { px: op.number(self.px, other.px), percent: op.number(self.percent, other.percent),
            percentage: self.percentage || other.percentage }
    }

    fn radius(self) -> String {
        if self.px == 0.0 || self.percent == 0.0 {
            Self { px: self.px.max(0.0), percent: self.percent.max(0.0), ..self }.css()
        } else { self.css() }
    }

    fn css(self) -> String {
        if self.percentage && self.px == 0.0 { return format!("{}%", self.percent); }
        if !self.percentage { return format!("{}px", self.px); }
        let sign = if self.px < 0.0 { '-' } else { '+' };
        format!("calc({}% {sign} {}px)", self.percent, self.px.abs())
    }
}

fn components(value: &str, sep: char) -> Vec<&str> {
    let mut depth = 0;
    value.split(|c| match c {
        '(' => { depth += 1; false }
        ')' => { depth -= 1; false }
        _ => c == sep && depth == 0,
    }).map(str::trim).filter(|s| !s.is_empty()).collect()
}

// The CSS parser has already validated and tokenized each SVG number and verb.
// Expand implicit repetitions (including moveto's implicit lineto) before matching.
struct Command {
    verb: char,
    origins: [&'static str; 2],
    args: Vec<Coord>,
    // With one radius, percentages use the normalized diagonal of the reference box.
    single_radius: bool,
}

fn svg_commands(data: &str) -> Option<Vec<Command>> {
    let mut tokens = data.split_whitespace().peekable();
    let mut out = Vec::new();
    let mut verb = ' ';
    while let Some(&next) = tokens.peek() {
        if next.len() == 1 && next.as_bytes()[0].is_ascii_alphabetic() {
            verb = tokens.next()?.chars().next()?;
        }
        let count = match verb.to_ascii_uppercase() {
            'M' | 'L' | 'T' => 2, 'H' | 'V' => 1, 'Q' | 'S' => 4,
            'C' => 6, 'A' => 7, 'Z' => 0, _ => return None,
        };
        let args = (0..count).map(|_| Some(Coord::number(tokens.next()?.parse().ok()?)))
            .collect::<Option<Vec<_>>>()?;
        let initial = out.is_empty();
        if initial && !verb.eq_ignore_ascii_case(&'M') { return None; }
        let command = if initial { 'M' } else if verb == 'z' { 'Z' } else { verb };
        out.push(Command { verb: command, origins: ["", ""], args, single_radius: false });
        verb = match verb { 'M' => 'L', 'm' => 'l', 'Z' | 'z' => ' ', other => other };
    }
    (!out.is_empty()).then_some(out)
}

impl Command {
    /// Moves every coordinate by `(dx, dy)`; radii, the rotation and the flags of an arc stay.
    fn shift(&mut self, dx: f32, dy: f32) {
        let a = &mut self.args;
        match self.verb.to_ascii_uppercase() {
            'H' => a[0].px += dx,
            'V' => a[0].px += dy,
            'A' => { a[5].px += dx; a[6].px += dy; }
            _ => for pair in a.chunks_mut(2) { pair[0].px += dx; pair[1].px += dy; },
        }
    }

    /// The current point after this absolute command, drawn from `cur` in a subpath begun at `start`.
    fn end(&self, cur: (f32, f32), start: (f32, f32)) -> (f32, f32) {
        let a = &self.args;
        match self.verb {
            'Z' => start,
            'H' => (a[0].px, cur.1),
            'V' => (cur.0, a[0].px),
            _ => (a[a.len() - 2].px, a[a.len() - 1].px),
        }
    }
}

/// Two `path()`s interpolate with every command absolute (CSS Shapes 1 §4.2); a
/// `path()` against a `shape()` keeps its relative commands to pair with `by`.
fn absolute_commands(commands: &mut [Command]) {
    let (mut cur, mut start) = ((0.0f32, 0.0f32), (0.0f32, 0.0f32));
    for c in commands.iter_mut() {
        if c.verb.is_ascii_lowercase() { c.shift(cur.0, cur.1); }
        c.verb = c.verb.to_ascii_uppercase();
        cur = c.end(cur, start);
        if c.verb == 'M' { start = cur; }
    }
}

/// Makes the commands of a path relative where those of `like` are, and absolute elsewhere.
fn match_relativity(commands: &mut [Command], like: &[Command]) {
    absolute_commands(commands);
    let (mut cur, mut start) = ((0.0f32, 0.0f32), (0.0f32, 0.0f32));
    for (c, like) in commands.iter_mut().zip(like) {
        let end = c.end(cur, start);
        if like.verb.is_ascii_lowercase() {
            c.shift(-cur.0, -cur.1);
            c.verb = c.verb.to_ascii_lowercase();
        }
        cur = end;
        if c.verb.eq_ignore_ascii_case(&'M') { start = cur; }
    }
}

fn shape_command(s: &str) -> Option<Command> {
    let mut parts = components(s, ' ');
    let mut origins = ["", ""];
    if let Some(with) = parts.iter().position(|p| *p == "with") {
        let mut i = with + 1;
        let mut point = 0;
        while i < parts.len() {
            match parts[i] {
                "/" => point = 1,
                "from" => {
                    origins[point] = match *parts.get(i + 1)? {
                        "start" => " from start", "end" => " from end", "origin" => " from origin", _ => return None,
                    };
                    parts.drain(i..i + 2);
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
    }
    let (verb, raw) = match parts.as_slice() {
        ["close"] => return Some(Command { verb: 'Z', origins: ["", ""], args: Vec::new(), single_radius: false }),
        ["from", x, y] => ('M', vec![*x, *y]),
        ["move" | "line" | "smooth", _, x, y] => (
            match parts[0] { "move" => 'M', "line" => 'L', _ => 'T' }, vec![*x, *y]),
        ["hline" | "vline", _, v] => (if parts[0] == "hline" { 'H' } else { 'V' }, vec![*v]),
        ["curve" | "smooth", _, x, y, "with", u, v] =>
            (if parts[0] == "curve" { 'Q' } else { 'S' }, vec![*u, *v, *x, *y]),
        ["curve", _, x, y, "with", u, v, "/", i, j] => ('C', vec![*u, *v, *i, *j, *x, *y]),
        ["arc", dir, x, y, "of", rx, rest @ ..] => {
            let mut args = vec![Coord::parse(rx)?, Coord::parse(rx)?, Coord::default(),
                Coord::default(), Coord::default(), Coord::parse(x)?, Coord::parse(y)?];
            let mut tail = rest.iter().copied().peekable();
            let ry = tail.peek().and_then(|v| Coord::parse(v));
            if let Some(ry) = ry { args[1] = ry; tail.next(); }
            while let Some(word) = tail.next() {
                match word {
                    "cw" => args[4].px = 1.0, "large" => args[3].px = 1.0,
                    "rotate" => args[2].px = tail.next()?.strip_suffix("deg")?.parse().ok()?,
                    _ => return None,
                }
            }
            return Some(Command { origins, verb: if *dir == "by" { 'a' } else { 'A' }, args, single_radius: ry.is_none() });
        }
        _ => return None,
    };
    let verb = if parts[1] == "by" { verb.to_ascii_lowercase() } else { verb };
    Some(Command { verb, origins, args: raw.into_iter().map(Coord::parse).collect::<Option<_>>()?, single_radius: false })
}

impl Command {
    fn compatible(&self, other: &Self) -> bool {
        if self.verb != other.verb || self.origins != other.origins || self.args.len() != other.args.len() { return false; }
        if self.single_radius == other.single_radius { return true; }
        // A single absolute length can expand to both axes without changing its basis.
        let circular = if self.single_radius { self } else { other };
        !circular.args[0].percentage
    }

    fn css(&self, path: bool, first: bool) -> Option<String> {
        let v = self.verb;
        if path {
            let args = self.args.iter().map(|a| a.px.to_string()).collect::<Vec<_>>();
            return Some(if args.is_empty() { v.to_string() } else { format!("{v} {}", args.join(" ")) });
        }
        let dir = if v.is_ascii_lowercase() { "by" } else { "to" };
        let args: Vec<_> = self.args.iter().map(|a| a.css()).collect();
        let [first_base, second_base] = self.origins;
        Some(match (v.to_ascii_uppercase(), args.as_slice()) {
            ('M', [x, y]) if first => format!("from {x} {y}"),
            ('M', [x, y]) => format!("move {dir} {x} {y}"),
            ('L', [x, y]) => format!("line {dir} {x} {y}"),
            ('H', [x]) => format!("hline {dir} {x}"),
            ('V', [y]) => format!("vline {dir} {y}"),
            ('T', [x, y]) => format!("smooth {dir} {x} {y}"),
            ('S', [u,v,x,y]) => format!("smooth {dir} {x} {y} with {u} {v}{first_base}"),
            ('Q', [u,v,x,y]) => format!("curve {dir} {x} {y} with {u} {v}{first_base}"),
            ('C', [u,v,i,j,x,y]) => format!("curve {dir} {x} {y} with {u} {v}{first_base} / {i} {j}{second_base}"),
            ('A', [rx,ry,_,_,_,x,y]) => {
                let mut s = format!("arc {dir} {x} {y} of {rx}");
                if !self.single_radius { s.push_str(&format!(" {ry}")); }
                if self.args[4].px != 0.0 { s.push_str(" cw"); }
                if self.args[3].px != 0.0 { s.push_str(" large"); }
                if self.args[2].px != 0.0 { s.push_str(&format!(" rotate {}deg", self.args[2].px)); }
                s
            }
            ('Z', []) => "close".into(),
            _ => return None,
        })
    }
}

struct ShapeCommands { path: bool, evenodd: bool, commands: Vec<Command> }

impl ShapeCommands {
    fn parse(value: &str) -> Option<Self> {
        let (name, args) = value.strip_suffix(')')?.split_once('(')?;
        match name {
            "path" => {
                let (rule, data) = args.split_once(',').unwrap_or(("", args));
                let data = data.trim().strip_prefix('"')?.strip_suffix('"')?;
                Some(Self { path: true, evenodd: rule == "evenodd", commands: svg_commands(data)? })
            }
            "shape" => {
                let rest = args.strip_prefix("evenodd ");
                let commands = components(rest.unwrap_or(args), ',').into_iter()
                    .map(shape_command).collect::<Option<_>>()?;
                Some(Self { path: false, evenodd: rest.is_some(), commands })
            }
            _ => None,
        }
    }
}

fn compatible_commands(a: &str, b: &str, absolute: bool) -> Option<(ShapeCommands, ShapeCommands)> {
    let (mut a, mut b) = (ShapeCommands::parse(a)?, ShapeCommands::parse(b)?);
    match (a.path, b.path) {
        (true, true) => {
            absolute_commands(&mut a.commands);
            absolute_commands(&mut b.commands);
        }
        (true, false) if absolute => match_relativity(&mut a.commands, &b.commands),
        (false, true) if absolute => match_relativity(&mut b.commands, &a.commands),
        _ => {}
    }
    if a.evenodd != b.evenodd || a.commands.len() != b.commands.len() { return None; }
    a.commands.iter().zip(&b.commands).all(|(x, y)| x.compatible(y)).then_some((a, b))
}

pub(crate) fn commands_interpolable(a: &str, b: &str) -> bool {
    compatible_commands(a, b, false).is_some()
}

/// Two `path()` or `shape()` command lists mixed at `p`, `None` when they do not pair up.
/// With `absolute`, the computed `path()` lost which of its commands were relative.
pub(crate) fn mix_commands(a: &str, b: &str, p: f32, absolute: bool) -> Option<String> {
    let (a, b) = compatible_commands(a, b, absolute)?;
    let path = a.path && b.path;
    let mut commands = Vec::with_capacity(a.commands.len());
    for (i, (mut x, y)) in a.commands.into_iter().zip(b.commands).enumerate() {
        x.single_radius &= y.single_radius;
        for (j, (u, v)) in x.args.iter_mut().zip(y.args).enumerate() {
            *u = u.blend(v, Blend::Mix(p));
            // An arc flag is set where its interpolated value is positive.
            if x.verb.eq_ignore_ascii_case(&'A') && matches!(j, 3 | 4) {
                u.px = f32::from(u.px > 0.0);
            }
        }
        commands.push(x.css(path, i == 0)?);
    }
    Some(if path {
        let rule = if a.evenodd { "evenodd, " } else { "" };
        format!("path({rule}\"{}\")", commands.join(" "))
    } else {
        let rule = if a.evenodd { "evenodd " } else { "" };
        format!("shape({rule}{})", commands.join(", "))
    })
}

// A reference box is serialized after a computed basic shape. The default is border-box.
pub(crate) fn shape_box(css: Option<&str>) -> (Option<&str>, &str) {
    if let Some((shape, reference)) = css.and_then(|s| s.rsplit_once(") ")).filter(|(_, suffix)| suffix.ends_with("-box")) {
        (css.map(|s| &s[..shape.len() + 1]), reference)
    } else {
        (css, "border-box")
    }
}

pub(crate) fn mix_view_box(a: &str, b: &str, p: f32) -> Option<String> {
    fn offsets(value: &str) -> Option<(&str, Vec<Coord>)> {
        let (name, args) = value.strip_suffix(')')?.split_once('(')?;
        let mut v = Vec::new();
        for (i, part) in components(args, ' ').into_iter().enumerate() {
            let coord = if name == "rect" && part == "auto" {
                Coord { percent: if matches!(i, 1 | 2) { 100. } else { 0. }, percentage: true, px: 0. }
            } else { Coord::parse(part)? };
            v.push(coord);
        }
        let v = match (name, v.as_slice()) {
            ("inset", [a]) => vec![*a; 4],
            ("inset", [a,b]) => vec![*a,*b,*a,*b],
            ("inset", [a,b,c]) => vec![*a,*b,*c,*b],
            ("inset" | "xywh" | "rect", [_,_,_,_]) => v,
            _ => return None,
        };
        Some((name, v))
    }
    fn as_inset(name: &str, v: &[Coord]) -> Vec<Coord> {
        let remaining = |a: Coord, b: Coord| Coord { px: -a.px-b.px, percent: 100.-a.percent-b.percent, percentage: true };
        match name {
            "rect" => vec![v[0], remaining(v[1], Coord::default()), remaining(v[2], Coord::default()), v[3]],
            "xywh" => vec![v[1], remaining(v[0],v[2]), remaining(v[1],v[3]), v[0]],
            _ => v.to_vec(),
        }
    }
    let ((name, mut a), (other, mut b)) = (offsets(a)?, offsets(b)?);
    let name = if name == other { name } else {
        a = as_inset(name, &a); b = as_inset(other, &b); "inset"
    };
    let values: Vec<_> = a.into_iter().zip(b).map(|(x, y)| x.blend(y, Blend::Mix(p)).css()).collect();
    let values = if name == "inset" { compress_sides(values) } else { values.join(" ") };
    Some(format!("{name}({values})"))
}

/// CSS Text 4 hyphenation limits interpolate as integers. A keyword must
/// match at both endpoints. Missing before/after fields default independently
/// of the word minimum, with the after minimum defaulting to the before minimum.
pub(crate) fn mix_hyphen_limits(lines: bool, a: &str, b: &str, p: f32) -> Option<String> {
    fn integer(a: &str, b: &str, p: f32) -> Option<i32> {
        let (a, b) = (a.parse::<i32>().ok()?, b.parse::<i32>().ok()?);
        Some((f64::from(a) + f64::from(p) * (f64::from(b) - f64::from(a)) + 0.5).floor() as i32)
    }
    if lines { return Some(integer(a, b, p)?.max(0).to_string()); }
    fn triple(css: &str) -> Option<[&str; 3]> {
        let mut words = css.split_ascii_whitespace();
        let first = words.next()?;
        let before = words.next().unwrap_or("auto");
        Some([first, before, words.next().unwrap_or(before)])
    }
    let mut out = Vec::new();
    for (a, b) in triple(a)?.into_iter().zip(triple(b)?) {
        out.push(if a == "auto" && b == "auto" { "auto".into() } else { integer(a, b, p)?.to_string() });
    }
    if out[2] == out[1] { out.pop(); }
    if out.len() == 2 && out[0] == out[1] { out.pop(); }
    Some(out.join(" "))
}

fn compress_sides(mut values: Vec<String>) -> String {
    if values[3] == values[1] {
        values.pop();
        if values[2] == values[0] {
            values.pop();
            if values[0] == values[1] { values.pop(); }
        }
    }
    values.join(" ")
}

/// The typed clip stores horizontal corner radii and polygon vertices. Carry
/// the second set of radii and polygon rounding through the computed CSS too.
pub(crate) fn shape_rounding(a: &str, b: &str, mixed: &str, op: Blend) -> Option<String> {
    fn radii(css: &str) -> Option<[Coord; 4]> {
        let Some((_, round)) = css.strip_suffix(')')?.split_once(" round ") else {
            return Some([Coord::default(); 4]);
        };
        let vertical = round.split_once(" / ").map_or(round, |(_, v)| v);
        let v = components(vertical, ' ').into_iter().map(Coord::parse).collect::<Option<Vec<_>>>()?;
        match v.as_slice() {
            [a] => Some([*a; 4]),
            [a, b] => Some([*a, *b, *a, *b]),
            [a, b, c] => Some([*a, *b, *c, *b]),
            [a, b, c, d] => Some([*a, *b, *c, *d]),
            _ => None,
        }
    }
    if mixed.starts_with("inset(") {
        let a = radii(a)?;
        let b = radii(b)?;
        let v = compress_sides(a.into_iter().zip(b).map(|(x, y)| x.blend(y, op).radius()).collect());
        let css = mixed.strip_suffix(')')?;
        let (body, h) = css.split_once(" round ").unwrap_or((css, "0px"));
        return Some(if h == v { mixed.to_owned() } else { format!("{body} round {h} / {v})") });
    }
    fn polygon_radius(css: &str) -> Option<f32> {
        let args = css.strip_prefix("polygon(")?;
        let head = args.strip_prefix("evenodd ").unwrap_or(args);
        let Some(value) = head.strip_prefix("round ") else { return Some(0.0) };
        value.split_once(',')?.0.strip_suffix("px")?.parse().ok()
    }
    let r = op.number(polygon_radius(a)?, polygon_radius(b)?).max(0.0);
    let args = mixed.strip_prefix("polygon(")?;
    let rule = if args.starts_with("evenodd, ") { "evenodd " } else { "" };
    Some(if r == 0.0 { mixed.to_owned() } else {
        format!("polygon({rule}round {r}px, {}", args.trim_start_matches("evenodd, "))
    })
}
