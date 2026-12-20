#![forbid(unsafe_code)]
//! Interpolation and composition of the extended longhands the style engine keeps
//! as computed text (`widows`, `column-width`, `shape-margin`, `border-image-*`,
//! `font-size-adjust`, the gap-rule insets, ...). Each computed value reads as a
//! list of numeric and keyword items; two values interpolate when their keyword
//! items agree and their numeric items pair up by type (CSS Values 4 §3).

use makepad_web_css::{ComputedStyle, PropId};
use PropId as P;

/// How a property's numeric items behave.
#[derive(Clone, Copy)]
struct Grammar {
    /// The lowest value the property admits; results clamp to it.
    min: Option<f64>,
    max: Option<f64>,
    integer: bool,
    /// One to four values that expand to the four sides (`border-image-*`).
    sides: bool,
    /// Lengths and percentages mix into `calc()`.
    mixed_lp: bool,
}

const fn g(min: Option<f64>, integer: bool, sides: bool, mixed_lp: bool) -> Grammar {
    Grammar { min, max: None, integer, sides, mixed_lp }
}

fn grammar(prop: P) -> Option<Grammar> {
    Some(match prop {
        P::Widows | P::Orphans | P::ColumnCount => g(Some(1.0), true, false, false),
        P::ColumnWidth | P::ShapeMargin => g(Some(0.0), false, false, true),
        P::ColumnRuleInsetCapStart | P::ColumnRuleInsetCapEnd | P::ColumnRuleInsetJunctionStart | P::ColumnRuleInsetJunctionEnd
        | P::RowRuleInsetCapStart | P::RowRuleInsetCapEnd | P::RowRuleInsetJunctionStart | P::RowRuleInsetJunctionEnd => g(None, false, false, true),
        P::ShapeImageThreshold => Grammar { max: Some(1.0), ..g(Some(0.0), false, false, false) },
        P::FontSizeAdjust | P::FontWidth => g(Some(0.0), false, false, false),
        P::FontVariationSettings => g(None, false, false, false),
        P::BorderImageOutset | P::BorderImageWidth | P::BorderImageSlice => g(Some(0.0), false, true, true),
        _ => return None,
    })
}

/// The longhands the style engine interpolates but which add here: `offset-*` and `baseline-shift`.
const ADD_ONLY: [P; 6] = [P::OffsetPath, P::OffsetDistance, P::OffsetRotate, P::OffsetPosition, P::OffsetAnchor, P::BaselineShift];

const CORNERS: [P; 4] = [P::CornerTopLeftShape, P::CornerTopRightShape, P::CornerBottomRightShape, P::CornerBottomLeftShape];

/// True for the properties this module interpolates by value: numeric lists, shapes and corner shapes.
pub(crate) fn is_ext_value_prop(prop: P) -> bool {
    grammar(prop).is_some() || prop == P::ShapeOutside || CORNERS.contains(&prop)
}

/// A computed `superellipse(K)` as its normalized half-corner point, which interpolates
/// linearly (CSS Borders 4 §corner-shape-interpolation): `0.5^(1/2^K)`, mirrored below 0.
fn superellipse_normal(css: &str) -> Option<f64> {
    let k = match css.strip_prefix("superellipse(")?.strip_suffix(')')? {
        "infinity" => f64::INFINITY,
        "-infinity" => f64::NEG_INFINITY,
        v => v.parse().ok()?,
    };
    let half = |k: f64| 0.5f64.powf(1.0 / k.exp2());
    Some(if k >= 0.0 { half(k) } else { 1.0 - half(-k) })
}

fn superellipse_css(n: f64) -> String {
    let k = |n: f64| (0.5f64.ln() / n.ln()).log2();
    let k = if n >= 1.0 { f64::INFINITY } else if n <= 0.0 { f64::NEG_INFINITY } else if n >= 0.5 { k(n) } else { -k(1.0 - n) };
    match k {
        f64::INFINITY => "superellipse(infinity)".into(),
        f64::NEG_INFINITY => "superellipse(-infinity)".into(),
        k => format!("superellipse({})", fmt_num(k)),
    }
}

/// The grammar a shape or motion value's numeric items follow.
fn shape_grammar() -> Grammar {
    g(None, false, false, true)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Unit {
    Number,
    Deg,
    Seconds,
    Dppx,
    /// A `<length-percentage>`: `px` and `%` parts; `kind` keeps how it was written.
    Lp(LpKind),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum LpKind {
    Px,
    Percent,
    Calc,
}

#[derive(Clone, PartialEq, Debug)]
enum Item {
    Num { v: f64, pct: f64, unit: Unit },
    Word(String),
    /// A function other than `calc()`: a basic shape, `ray()`, `superellipse()`.
    Func(String, Vec<Item>),
}

fn parse_item(t: &str) -> Item {
    let num = |s: &str| s.parse::<f64>().ok().filter(|v| v.is_finite());
    if let Some(v) = num(t) {
        return Item::Num { v, pct: 0.0, unit: Unit::Number };
    }
    if let Some(v) = t.strip_suffix("px").and_then(num) {
        return Item::Num { v, pct: 0.0, unit: Unit::Lp(LpKind::Px) };
    }
    if let Some(pct) = t.strip_suffix('%').and_then(num) {
        return Item::Num { v: 0.0, pct, unit: Unit::Lp(LpKind::Percent) };
    }
    if let Some(v) = t.strip_suffix("deg").and_then(num) {
        return Item::Num { v, pct: 0.0, unit: Unit::Deg };
    }
    if let Some(v) = t.strip_suffix("dppx").and_then(num) {
        return Item::Num { v, pct: 0.0, unit: Unit::Dppx };
    }
    if let Some(v) = t.strip_suffix('s').and_then(num) {
        return Item::Num { v, pct: 0.0, unit: Unit::Seconds };
    }
    if let Some((pct, v)) = calc_lp(t) {
        return Item::Num { v, pct, unit: Unit::Lp(LpKind::Calc) };
    }
    if let Some((name, args)) = t.strip_suffix(')').and_then(|f| f.split_once('(')) {
        if !name.is_empty() && !name.eq_ignore_ascii_case("calc") && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
            return Item::Func(name.to_owned(), items(args));
        }
    }
    Item::Word(t.to_owned())
}

/// `calc(N% + Mpx)` / `calc(N% - Mpx)` as the engine serializes a mixed length-percentage.
fn calc_lp(t: &str) -> Option<(f64, f64)> {
    let inner = t.strip_prefix("calc(")?.strip_suffix(')')?;
    let mut parts = inner.split(' ');
    let pct: f64 = parts.next()?.strip_suffix('%')?.parse().ok()?;
    let sign = match parts.next()? { "+" => 1.0, "-" => -1.0, _ => return None };
    let px: f64 = parts.next()?.strip_suffix("px")?.parse().ok()?;
    parts.next().is_none().then_some((pct, sign * px))
}

/// Splits computed text into items: whitespace and commas separate, parentheses group.
fn items(text: &str) -> Vec<Item> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0usize, None::<usize>);
    let flush = |s: &str, out: &mut Vec<Item>| if !s.is_empty() { out.push(parse_item(s)) };
    for (i, c) in text.char_indices() {
        match c {
            '(' => { depth += 1; start.get_or_insert(i); }
            ')' => depth = depth.saturating_sub(1),
            ' ' | ',' if depth == 0 => {
                if let Some(s) = start.take() { flush(&text[s..i], &mut out); }
                if c == ',' { out.push(Item::Word(",".into())); }
            }
            _ => { start.get_or_insert(i); }
        }
    }
    if let Some(s) = start { flush(&text[s..], &mut out); }
    out
}

/// Expands `border-image-*` sides to four, keeping trailing keywords (`fill`).
fn expand_sides(mut list: Vec<Item>) -> Option<Vec<Item>> {
    let n = list.iter().take_while(|i| matches!(i, Item::Num { .. }) || matches!(i, Item::Word(w) if w == "auto")).count();
    if !(1..=4).contains(&n) { return None; }
    let rest = list.split_off(n);
    let pick = |k: usize| list[k].clone();
    let mut sides = match n {
        1 => vec![pick(0), pick(0), pick(0), pick(0)],
        2 => vec![pick(0), pick(1), pick(0), pick(1)],
        3 => vec![pick(0), pick(1), pick(2), pick(1)],
        _ => list,
    };
    sides.extend(rest);
    Some(sides)
}

/// A CSS number to six significant digits.
pub(crate) fn fmt_num(v: f64) -> String {
    if v == 0.0 || !v.is_finite() { return "0".into(); }
    let abs = v.abs();
    if (1e-6..1e6).contains(&abs) {
        let factor = 10f64.powi(5 - abs.log10().floor() as i32);
        let r = (v * factor).round() / factor;
        return if r == 0.0 { "0".into() } else { format!("{}", r as f32) };
    }
    format!("{}", v as f32)
}

fn serialize_item(item: &Item) -> String {
    match item {
        Item::Word(w) => w.clone(),
        Item::Func(name, args) if name == "inset" => format!("inset({})", serialize_inset(args)),
        Item::Func(name, args) => format!("{name}({})", serialize(args, false)),
        Item::Num { v, unit: Unit::Number, .. } => fmt_num(*v),
        Item::Num { v, unit: Unit::Deg, .. } => format!("{}deg", fmt_num(*v)),
        Item::Num { v, unit: Unit::Seconds, .. } => format!("{}s", fmt_num(*v)),
        Item::Num { v, unit: Unit::Dppx, .. } => format!("{}dppx", fmt_num(*v)),
        Item::Num { v, unit: Unit::Lp(LpKind::Px), .. } => format!("{}px", fmt_num(*v)),
        Item::Num { pct, unit: Unit::Lp(LpKind::Percent), .. } => format!("{}%", fmt_num(*pct)),
        Item::Num { v, pct, unit: Unit::Lp(LpKind::Calc) } => {
            // The percentage stays at zero: the sum still refers to the percentage basis.
            if *v == 0.0 { return format!("{}%", fmt_num(*pct)); }
            let sign = if *v < 0.0 { '-' } else { '+' };
            format!("calc({}% {sign} {}px)", fmt_num(*pct), fmt_num(v.abs()))
        }
    }
}

fn serialize(list: &[Item], sides: bool) -> String {
    let mut parts: Vec<String> = list.iter().map(serialize_item).collect();
    if sides && parts.len() >= 4 {
        let rest = parts.split_off(4);
        if parts[3] == parts[1] {
            parts.pop();
            if parts[2] == parts[0] {
                parts.pop();
                if parts[1] == parts[0] { parts.pop(); }
            }
        }
        parts.extend(rest);
    }
    parts.join(" ").replace(" ,", ",")
}

/// Combines each numeric pair with `f(a, b)` on both the length and the percentage part.
fn combine(g: Grammar, a: &[Item], b: &[Item], f: &dyn Fn(f64, f64) -> f64) -> Option<Vec<Item>> {
    if a.len() != b.len() { return None; }
    a.iter().zip(b).map(|(x, y)| match (x, y) {
        (Item::Word(x), Item::Word(y)) => (x == y).then(|| Item::Word(x.clone())),
        (Item::Func(n1, a1), Item::Func(n2, a2)) if n1 == n2 => {
            let (a1, a2) = normalize_shape_args(n1, a1, a2)?;
            // A scale factor combines around its identity: `scale(2)` plus `scale(3)` is `scale(4)`.
            let args = if is_scale(n1) { combine(g, &a1, &a2, &|u, v| f(u - 1.0, v - 1.0) + 1.0)? } else { combine(g, &a1, &a2, f)? };
            Some(Item::Func(n1.clone(), args))
        }
        (Item::Num { v: v1, pct: p1, unit: u1 }, Item::Num { v: v2, pct: p2, unit: u2 }) => {
            let unit = match (u1, u2) {
                (Unit::Lp(k1), Unit::Lp(k2)) if k1 == k2 && *k1 != LpKind::Calc => Unit::Lp(*k1),
                (Unit::Lp(_), Unit::Lp(_)) if g.mixed_lp => Unit::Lp(LpKind::Calc),
                (u1, u2) if u1 == u2 => *u1,
                _ => return None,
            };
            let (mut v, mut pct) = (f(*v1, *v2), f(*p1, *p2));
            if g.integer { v = (v + 0.5).floor(); }
            if unit != Unit::Lp(LpKind::Calc) {
                if let Some(min) = g.min { v = v.max(min); pct = pct.max(min); }
                if let Some(max) = g.max { v = v.min(max); pct = pct.min(max); }
            }
            Some(Item::Num { v, pct, unit })
        }
        _ => None,
    }).collect()
}

fn is_scale(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "scale" | "scalex" | "scaley" | "scalez" | "scale3d")
}

/// The identity of a transform function: zero translations, angles and skews, unit scales and
/// the unit matrix; a `rotate3d()` keeps its axis. `None` for `perspective()`, whose identity
/// is `none`.
fn transform_identity(item: &Item) -> Option<Item> {
    let Item::Func(name, args) = item else { return None };
    let lower = name.to_ascii_lowercase();
    let ones: &[usize] = match lower.as_str() {
        "matrix" => &[0, 3],
        "matrix3d" => &[0, 5, 10, 15],
        "perspective" => return None,
        _ => &[],
    };
    let mut k = 0;
    let args = args.iter().map(|a| match a {
        Item::Num { unit, .. } => {
            let one = is_scale(&lower) || ones.contains(&k) || (lower == "rotate3d" && *unit == Unit::Number);
            k += 1;
            let v = if lower == "rotate3d" && one { a.clone() } else { Item::Num { v: if one { 1.0 } else { 0.0 }, pct: 0.0, unit: *unit } };
            Some(v)
        }
        Item::Word(_) => Some(a.clone()),
        Item::Func(..) => None,
    }).collect::<Option<_>>()?;
    Some(Item::Func(name.clone(), args))
}

/// Combines two computed values item by item with `f`: numbers and dimensions of one unit,
/// percentages, and lengths with percentages through `calc()`; keywords and commas must agree;
/// functions of one name combine argument by argument. `None` when the items do not pair up.
pub(crate) fn combine_values(a: &str, b: &str, integer: bool, f: &dyn Fn(f64, f64) -> f64) -> Option<String> {
    let list = combine(g(None, integer, false, true), &items(a), &items(b), f)?;
    Some(serialize(&list, false))
}

/// Mixes two transform lists at `p`, function by function with `f`, the shorter one padded with
/// identities; from the first pair of different functions on, as one matrix each
/// (CSS Transforms 1 §9). `None` when those matrices do not mix.
pub(crate) fn mix_transforms(a: &str, b: &str, p: f32, f: &dyn Fn(f64, f64) -> f64) -> Option<String> {
    let (mut x, mut y) = (items(a), items(b));
    let (short, long) = if x.len() < y.len() { (&mut x, &y) } else { (&mut y, &x) };
    if let Some(rest) = long[short.len()..].iter().map(transform_identity).collect::<Option<Vec<_>>>() {
        short.extend(rest);
    }
    let grammar = g(None, false, false, true);
    let paired: Vec<Item> = x.iter().zip(&y)
        .map_while(|(x, y)| combine(grammar, std::slice::from_ref(x), std::slice::from_ref(y), f)).flatten().collect();
    let mut text = serialize(&paired, false);
    let (x, y) = (&x[paired.len()..], &y[paired.len()..]);
    if !x.is_empty() || !y.is_empty() {
        if !text.is_empty() { text.push(' '); }
        text += &crate::anim_transform3d::mix_matrix_text(&serialize(x, false), &serialize(y, false), p)?;
    }
    Some(text)
}

fn zero_px() -> Item {
    Item::Num { v: 0.0, pct: 0.0, unit: Unit::Lp(LpKind::Px) }
}

fn word(w: &str) -> Item {
    Item::Word(w.into())
}

/// Expands one to four values to the four sides or corners.
fn four(list: &[Item]) -> Option<Vec<Item>> {
    Some(match list {
        [a] => vec![a.clone(), a.clone(), a.clone(), a.clone()],
        [a, b] => vec![a.clone(), b.clone(), a.clone(), b.clone()],
        [a, b, c] => vec![a.clone(), b.clone(), c.clone(), b.clone()],
        [_, _, _, _] => list.to_vec(),
        _ => return None,
    })
}

/// `inset(<edges>{1,4} [round <radii>{1,4} [/ <radii>{1,4}]]?)` as twelve items:
/// four edges, `round`, four horizontal and four vertical radii.
fn expand_inset(args: &[Item]) -> Option<Vec<Item>> {
    let round = args.iter().position(|i| *i == word("round"));
    let mut out = four(&args[..round.unwrap_or(args.len())])?;
    out.push(word("round"));
    let Some(r) = round else {
        out.extend(std::iter::repeat_n(zero_px(), 8));
        return Some(out);
    };
    let radii = &args[r + 1..];
    let slash = radii.iter().position(|i| *i == word("/"));
    let h = four(&radii[..slash.unwrap_or(radii.len())])?;
    let v = match slash { Some(k) => four(&radii[k + 1..])?, None => h.clone() };
    out.extend(h);
    out.extend(v);
    Some(out)
}

fn serialize_inset(args: &[Item]) -> String {
    let expanded = args.len() == 13 && args[4] == word("round");
    let Some(args) = (if expanded { Some(args.to_vec()) } else { expand_inset(args) }) else { return serialize(args, false) };
    let compress = |items: &[Item]| {
        let mut v: Vec<String> = items.iter().map(serialize_item).collect();
        if v[3] == v[1] { v.pop(); if v[2] == v[0] { v.pop(); if v[1] == v[0] { v.pop(); } } }
        v.join(" ")
    };
    // A mixed length and percentage radius stays, even at zero.
    let zero = |i: &Item| matches!(i, Item::Num { v, pct, unit } if *v == 0.0 && *pct == 0.0 && *unit != Unit::Lp(LpKind::Calc));
    let mut css = compress(&args[..4]);
    if !args[5..].iter().all(zero) {
        let (h, v) = (compress(&args[5..9]), compress(&args[9..13]));
        css = if h == v { format!("{css} round {h}") } else { format!("{css} round {h} / {v}") };
    }
    css
}

/// `polygon([evenodd]? [round <radius>]?, <points>)` with its radius written out.
fn expand_polygon(args: &[Item]) -> Vec<Item> {
    let mut out = args.to_vec();
    if args.contains(&word("round")) { return out; }
    let even = args.first() == Some(&word("evenodd"));
    out.splice(usize::from(even)..usize::from(even), [word("round"), zero_px()]);
    if !even { out.insert(2, word(",")); }
    out
}

/// Omits the zero radius of a `polygon()`, as computed ones do.
fn compact_polygon(args: &mut Vec<Item>) {
    let Some(at) = args.iter().position(|i| *i == word("round")) else { return };
    if !matches!(args.get(at + 1), Some(Item::Num { v, pct, .. }) if *v == 0.0 && *pct == 0.0) { return; }
    let comma = at == 0 && args.get(2) == Some(&word(","));
    args.drain(at..at + 2 + usize::from(comma));
}

/// Brings two argument lists of the same shape function to one form, so that an
/// omitted part (an `inset()`'s or `polygon()`'s radii, a circle's centre) pairs with its default.
fn normalize_shape_args(name: &str, a: &[Item], b: &[Item]) -> Option<(Vec<Item>, Vec<Item>)> {
    match name {
        "inset" => Some((expand_inset(a)?, expand_inset(b)?)),
        "polygon" => Some((expand_polygon(a), expand_polygon(b))),
        "circle" | "ellipse" => {
            let at = |l: &[Item]| l.iter().any(|i| *i == word("at"));
            // Only explicit radii combine; an omitted one is the `closest-side` keyword.
            let explicit = |l: &[Item]| matches!(l.first(), Some(Item::Num { .. })) && !matches!(l.get(1), Some(Item::Word(w)) if w != "at");
            if !explicit(a) || !explicit(b) { return None; }
            let centre = |l: &[Item]| {
                let mut l = l.to_vec();
                if !at(&l) {
                    let half = Item::Num { v: 0.0, pct: 50.0, unit: Unit::Lp(LpKind::Percent) };
                    l.extend([word("at"), half.clone(), half]);
                }
                l
            };
            if at(a) == at(b) { Some((a.to_vec(), b.to_vec())) } else { Some((centre(a), centre(b))) }
        }
        _ => Some((a.to_vec(), b.to_vec())),
    }
}

/// Radii are non-negative: a circle's or ellipse's before `at`, an `inset()`'s or `polygon()`'s after `round`.
/// A mixed length and percentage clamps when neither part is positive; otherwise its sign
/// depends on the reference box.
fn clamp_radii(shape: &mut Item) {
    let Item::Func(name, args) = shape else { return };
    let range = match name.as_str() {
        "circle" | "ellipse" => 0..args.iter().position(|i| *i == word("at")).unwrap_or(args.len()),
        "inset" if args.len() == 13 => 5..13,
        "polygon" => match args.iter().position(|i| *i == word("round")) {
            Some(at) => at + 1..at + 2,
            None => return,
        },
        _ => return,
    };
    for r in &mut args[range] {
        if let Item::Num { v, pct, unit } = r {
            if *unit != Unit::Lp(LpKind::Calc) || (*v <= 0.0 && *pct <= 0.0) { *v = v.max(0.0); *pct = pct.max(0.0); }
        }
    }
    if name == "polygon" { compact_polygon(args); }
}

/// Splits a computed shape from its reference box.
fn split_box(css: &str) -> (&str, &str) {
    match crate::anim_interp::shape_box(Some(css)) {
        (Some(shape), reference) if shape.len() < css.len() => (shape, reference),
        _ => (css, ""),
    }
}

/// Mixes (at `p`) or adds two computed shapes of `prop`: `path()`/`shape()` command lists or basic shapes.
fn shape_value(prop: P, a: &str, b: &str, p: Option<f32>) -> Option<String> {
    let ((x, bx), (y, by)) = (split_box(a), split_box(b));
    if bx != by { return None; }
    let commands = |s: &str| s.starts_with("path(") || s.starts_with("shape(");
    let mixed = if commands(x) && commands(y) {
        crate::anim_interp::mix_commands(x, y, p?, prop == P::ShapeOutside)?
    } else {
        let ([sa @ Item::Func(..)], [sb @ Item::Func(..)]) = (&items(x)[..], &items(y)[..]) else { return None };
        let mut list = match p {
            Some(p) => combine(shape_grammar(), std::slice::from_ref(sa), std::slice::from_ref(sb), &lerp(p))?,
            None => combine(shape_grammar(), std::slice::from_ref(sa), std::slice::from_ref(sb), &|u, v| u + v)?,
        };
        list.iter_mut().for_each(clamp_radii);
        serialize(&list, false)
    };
    Some(if bx.is_empty() { mixed } else { format!("{mixed} {bx}") })
}

fn lerp(p: f32) -> impl Fn(f64, f64) -> f64 {
    let p = f64::from(p);
    move |u, v| if p == 0.0 { u } else if p == 1.0 { v } else { u * (1.0 - p) + v * p }
}

/// The interpolated shape of `offset-path` or `shape-outside`, `None` when the pair flips.
pub(crate) fn mix_shape(prop: P, a: &ComputedStyle, b: &ComputedStyle, p: f32) -> Option<String> {
    shape_value(prop, &computed_text(a, prop), &computed_text(b, prop), Some(p))
}

fn computed_text(s: &ComputedStyle, prop: P) -> String {
    makepad_web_css::serialize_computed_property(s, None, None, Default::default(), prop.name())
}

fn pair(prop: P, a: &ComputedStyle, b: &ComputedStyle) -> Option<(Grammar, Vec<Item>, Vec<Item>)> {
    let g = grammar(prop)?;
    let (x, y) = (items(&computed_text(a, prop)), items(&computed_text(b, prop)));
    if g.sides { Some((g, expand_sides(x)?, expand_sides(y)?)) } else { Some((g, x, y)) }
}

/// The value of `prop` at progress `p` from `a` to `b`, `None` when the pair flips discretely.
pub(crate) fn mix_ext_value(prop: P, a: &ComputedStyle, b: &ComputedStyle, p: f32) -> Option<String> {
    if prop == P::ShapeOutside { return mix_shape(prop, a, b, p); }
    if CORNERS.contains(&prop) {
        let (x, y) = (superellipse_normal(&computed_text(a, prop))?, superellipse_normal(&computed_text(b, prop))?);
        return Some(superellipse_css(lerp(p)(x, y)));
    }
    let (g, x, y) = pair(prop, a, b)?;
    let list = combine(g, &x, &y, &lerp(p))?;
    Some(serialize(&list, g.sides))
}

/// True when `add_ext_value` composes `prop`.
pub(crate) fn adds_ext_value(prop: P) -> bool {
    is_ext_value_prop(prop) || ADD_ONLY.contains(&prop)
}

/// `underlying + value` for an additive or accumulating keyframe, `None` when the
/// pair does not add (the keyframe value then replaces the underlying one).
pub(crate) fn add_ext_value(prop: P, underlying: &ComputedStyle, value: &ComputedStyle) -> Option<String> {
    if CORNERS.contains(&prop) { return None; }
    if matches!(prop, P::ShapeOutside | P::OffsetPath) {
        return shape_value(prop, &computed_text(underlying, prop), &computed_text(value, prop), None);
    }
    let (g, x, y) = match grammar(prop) {
        Some(_) => pair(prop, underlying, value)?,
        None => (shape_grammar(), items(&computed_text(underlying, prop)), items(&computed_text(value, prop))),
    };
    let list = combine(g, &x, &y, &|u, v| u + v)?;
    Some(serialize(&list, g.sides))
}

/// Stores computed text for an extended longhand.
pub(crate) fn store_ext_value(out: &mut ComputedStyle, prop: P, value: String) {
    if prop.is_inherited() {
        let inh = std::sync::Arc::make_mut(&mut out.inherited);
        let ext = inh.ext.get_or_insert_with(Default::default);
        std::sync::Arc::make_mut(ext).set_extra(prop, Some(value));
    } else {
        out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mix(prop: P, a: &str, b: &str, p: f32) -> Option<String> {
        let (g, x, y) = (grammar(prop).unwrap(), items(a), items(b));
        let (x, y) = if g.sides { (expand_sides(x)?, expand_sides(y)?) } else { (x, y) };
        combine(g, &x, &y, &lerp(p)).map(|l| serialize(&l, g.sides))
    }

    #[test]
    fn basic_shapes_mix_by_function_and_expand_omitted_parts() {
        let mix = |a, b, p| shape_value(P::OffsetPath, a, b, Some(p));
        assert_eq!(mix("circle(100% at 0% 0%)", "circle(50% at 25% 25%)", -0.3).as_deref(), Some("circle(115% at -7.5% -7.5%)"));
        assert_eq!(mix("circle(10px)", "inset(20px)", 0.5), None);
        assert_eq!(mix("inset(10px)", "inset(20px 30px round 4px)", 0.5).as_deref(), Some("inset(15px 20px round 2px)"));
        for (a, b, half) in [
            ("polygon(0px 0px, 4px 4px)", "polygon(round 8px, 0px 0px, 8px 4px)", "polygon(round 4px, 0px 0px, 6px 4px)"),
            ("polygon(evenodd, 0px 0px)", "polygon(evenodd round 8px, 4px 0px)", "polygon(evenodd round 4px, 2px 0px)"),
        ] {
            assert_eq!(mix(a, b, 0.5).as_deref(), Some(half));
            assert_eq!((mix(a, b, 0.).as_deref(), mix(a, b, 1.).as_deref()), (Some(a), Some(b)));
        }
        assert_eq!(mix("polygon(round 8px, 0px 0px)", "polygon(round 4px, 0px 0px)", 3.).as_deref(), Some("polygon(0px 0px)"));
        assert_eq!(mix("polygon(0px 0px)", "polygon(evenodd, 0px 0px)", 0.5), None);
        assert_eq!(mix("circle(10px)", "circle(20px at 0% 0%)", 0.5).as_deref(), Some("circle(15px at 25% 25%)"));
        assert_eq!(mix("polygon(0px 0px, 10px 10px)", "polygon(10px 10px, 20px 0px)", 0.5).as_deref(), Some("polygon(5px 5px, 15px 5px)"));
        assert_eq!(mix("circle(10px) view-box", "circle(20px)", 0.5), None);
        assert_eq!(mix("ellipse(10px 20% at 0% 0%)", "ellipse(20px 10% at 0% 0%)", -3.0).as_deref(), Some("ellipse(0px 50% at 0% 0%)"));
        assert_eq!(shape_value(P::OffsetPath, "ray(20deg sides)", "ray(7deg sides)", None).as_deref(), Some("ray(27deg sides)"));
        assert_eq!(mix(r#"path("m 50 60 h 20 z l 10 0")"#, r#"path("M 10 140 H 270 Z L 20 140")"#, 0.5).as_deref(),
            Some(r#"path("M 30 100 H 170 Z L 40 100")"#));
        assert_eq!(mix("inset(5px calc(150% - 5px) 1px 1px)", "inset(10px calc(0% - 10px) 1px 1px)", 1.0).as_deref(), Some("inset(10px calc(0% - 10px) 1px 1px)"));
        for (a, b) in [("circle(farthest-side at 0% 0%)", "circle(farthest-side at 9% 9%)"), ("circle(at 0% 0%)", "circle(at 9% 9%)"),
            ("ellipse(1px closest-side at 0% 0%)", "ellipse(1px closest-side at 9% 9%)")] {
            assert_eq!(mix(a, b, 0.5), None, "{a}");
        }
        // The computed `path()` of `shape-outside` is absolute and follows the `shape()` it pairs with.
        let (path, shape) = (r#"path("M 5 5 S 5 85 15 15 T 45 35")"#, "shape(from 15px 15px, smooth by 20px 0px with 10px 60px, smooth by 20px 30px)");
        assert_eq!(shape_value(P::ShapeOutside, path, shape, Some(0.5)).as_deref(),
            Some("shape(from 10px 10px, smooth by 15px 5px with 5px 70px, smooth by 25px 25px)"));
        assert_eq!(mix(path, shape, 0.5), None);
    }

    #[test]
    fn numeric_items_mix_by_type_and_clamp_to_the_property_range() {
        assert_eq!(mix(P::Widows, "10", "20", -3.0).as_deref(), Some("1"));
        assert_eq!(mix(P::ColumnCount, "10", "20", 0.25).as_deref(), Some("13"));
        assert_eq!(mix(P::ColumnCount, "auto", "20", 0.25), None);
        assert_eq!(mix(P::ShapeMargin, "10px", "50%", 0.5).as_deref(), Some("calc(25% + 5px)"));
        assert_eq!(mix(P::ShapeImageThreshold, "0.6", "0.8", 2.0).as_deref(), Some("1"));
        assert_eq!(mix(P::ColumnRuleInsetCapStart, "5px", "15px", -0.3).as_deref(), Some("2px"));
        assert_eq!(mix(P::FontSizeAdjust, "cap-height 0.5", "cap-height 1", 0.5).as_deref(), Some("cap-height 0.75"));
        assert_eq!(mix(P::FontSizeAdjust, "cap-height 0.5", "1", 0.5), None);
        assert_eq!(mix(P::FontVariationSettings, "\"test\" 50, \"abcd\" 2", "\"test\" 100, \"abcd\" 4", 0.5).as_deref(),
            Some("\"test\" 75, \"abcd\" 3"));
    }

    #[test]
    fn superellipse_interpolates_its_normalized_corner_point() {
        let mix = |a: &str, b: &str, p: f32| superellipse_css(lerp(p)(superellipse_normal(a).unwrap(), superellipse_normal(b).unwrap()));
        assert!(mix("superellipse(1)", "superellipse(0)", 0.6).starts_with("superellipse(0.36"));
        assert!(mix("superellipse(1)", "superellipse(0)", -0.3).starts_with("superellipse(1.40"));
        assert!(mix("superellipse(1)", "superellipse(0)", 1.5).starts_with("superellipse(-0.45"));
        assert_eq!(mix("superellipse(infinity)", "superellipse(-infinity)", 0.0), "superellipse(infinity)");
    }

    #[test]
    fn border_image_sides_expand_and_compress() {
        assert_eq!(mix(P::BorderImageOutset, "1 2 3 4", "5", 0.5).as_deref(), Some("3 3.5 4 4.5"));
        assert_eq!(mix(P::BorderImageSlice, "10% fill", "20% 30% fill", 0.5).as_deref(), Some("15% 20% fill"));
        assert_eq!(mix(P::BorderImageSlice, "10% fill", "20%", 0.5), None);
        assert_eq!(mix(P::BorderImageWidth, "1 auto", "3 auto", 0.5).as_deref(), Some("2 auto"));
        assert_eq!(mix(P::BorderImageWidth, "10px", "2", 0.5), None);
    }
}
