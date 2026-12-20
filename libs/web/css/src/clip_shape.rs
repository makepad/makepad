//! Extended `clip-path` parsing & serialization: CSS Shapes 1/2 `path()`,
//! `shape()`, `<geometry-box>` (including `half-border-box`), `url()`,
//! elliptical `inset(... round h / v)`, `xywh()`, `rect()`, 1-radius `ellipse()`,
//! and `polygon(round ...)`.
#![forbid(unsafe_code)]

use std::fmt::Write;
use crate::calc::{parse_angle_ctx, parse_length, parse_length_percentage};
use crate::calc_serialize::serialize_math_fn;
use crate::cssom_serialize::{lp_computed, sides};
use crate::cssom_specified::{fmt_f32, ser_lp, ser_position, ser_single_lp_or_kw};
use crate::shorthand::{expand_quad, ident_in};
use crate::tokenizer::{quoted_string, Token};
use crate::values::{comp_function, comp_ident, components, split_commas, split_components, LengthCtx, LengthPercentage};

pub(crate) const GEOMETRY_BOXES: &[&str] = &[
    "border-box", "padding-box", "content-box", "margin-box",
    "fill-box", "stroke-box", "view-box", "half-border-box",
];

pub(crate) fn geometry_box_kw(c: &[Token]) -> Option<&'static str> {
    crate::shorthand::keyword_in(c, GEOMETRY_BOXES)
}

/// Parses `round <h>{1,4} [/ <v>{1,4}]?` for `inset()`, `xywh()`, `rect()`.
/// Returns `(h_lps, optional_v_lps)`.
pub(crate) fn parse_round_radii(
    comps: &[&[Token]],
    ctx: &LengthCtx,
) -> Option<([LengthPercentage; 4], Option<[LengthPercentage; 4]>)> {
    let slash = comps.iter().position(|c| matches!(*c, [Token::Delim('/')]));
    let parse_side = |slice: &[&[Token]]| -> Option<[LengthPercentage; 4]> {
        if !(1..=4).contains(&slice.len()) {
            return None;
        }
        let mut lps = Vec::with_capacity(slice.len());
        for c in slice {
            if crate::values::negative_literal(c) {
                return None;
            }
            let lp = parse_length_percentage(c, ctx)?;
            if matches!(lp, LengthPercentage::Px(v) | LengthPercentage::Percent(v) if v < 0.0) {
                return None;
            }
            lps.push(lp);
        }
        expand_quad(lps)
    };
    match slash {
        None => Some((parse_side(comps)?, None)),
        Some(i) => Some((parse_side(&comps[..i])?, Some(parse_side(&comps[i + 1..])?))),
    }
}

pub(crate) fn format_round_computed(h: &[LengthPercentage; 4], v: Option<&[LengthPercentage; 4]>) -> Option<String> {
    let all_zero = |a: &[LengthPercentage; 4]| a.iter().all(|r| *r == LengthPercentage::ZERO || *r == LengthPercentage::Percent(0.0));
    if all_zero(h) && v.is_none_or(all_zero) {
        return None;
    }
    let hs = sides(std::array::from_fn(|i| crate::cssom_serialize_fx::coordinate(&h[i])));
    match v {
        Some(vr) => {
            let vs = sides(std::array::from_fn(|i| crate::cssom_serialize_fx::coordinate(&vr[i])));
            Some(if vs == hs { hs } else { format!("{hs} / {vs}") })
        }
        None => Some(hs),
    }
}

fn ser_round_specified(comps: &[&[Token]], omit_zero: bool) -> Option<Option<String>> {
    let slash = comps.iter().position(|c| matches!(*c, [Token::Delim('/')]));
    let one = |slice: &[&[Token]]| -> Option<(String, bool)> {
        if !(1..=4).contains(&slice.len()) {
            return None;
        }
        let vals: Vec<String> = slice.iter().map(|c| ser_lp(c)).collect::<Option<_>>()?;
        let is_zero = vals.iter().all(|s| s == "0px");
        Some((sides(expand_quad(&vals)?), is_zero))
    };
    match slash {
        None => {
            let (hs, hz) = one(comps)?;
            Some((!(omit_zero && hz)).then_some(hs))
        }
        Some(i) => {
            let (hs, hz) = one(&comps[..i])?;
            let (vs, vz) = one(&comps[i + 1..])?;
            if omit_zero && hz && vz {
                return Some(None);
            }
            Some(Some(if vs == hs { hs } else { format!("{hs} / {vs}") }))
        }
    }
}

/// Validates and canonically serializes SVG path data inside CSS `path("...")`.
fn canonicalize_svg_path(raw: &str, computed: bool) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut tokens: Vec<String> = Vec::new();
    let mut saw_cmd = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || b == b',' {
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() {
            let ch = b as char;
            if !matches!(ch, 'M' | 'm' | 'L' | 'l' | 'H' | 'h' | 'V' | 'v' | 'C' | 'c' | 'S' | 's' | 'Q' | 'q' | 'T' | 't' | 'A' | 'a' | 'Z' | 'z') {
                return None;
            }
            saw_cmd = true;
            tokens.push(if ch == 'z' { "Z".to_owned() } else { ch.to_string() });
            i += 1;
            continue;
        }
        if !saw_cmd {
            return None;
        }
        // Parse a number (optional sign, digits, optional decimal, optional exponent).
        let start = i;
        if matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let mut digits = false;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            digits = true;
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                digits = true;
                i += 1;
            }
        }
        if !digits {
            return None;
        }
        if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
            let exp_start = i;
            i += 1;
            if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                i += 1;
            }
            let d0 = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == d0 {
                i = exp_start;
            }
        }
        let n: f64 = raw[start..i].parse().ok()?;
        tokens.push(if n == 0.0 { "0".to_owned() } else { format!("{n}") });
    }
    let input = tokens.iter().map(String::as_str);
    if computed { return absolute_path(input); }
    path_commands(input, false, |_, _| Some(()))?;
    Some(tokens.join(" "))
}

/// Expand implicit repetitions and validate each command. For path/path pairs
/// coordinates resolve against the point at the beginning of each command (SVG 2 §9).
/// For path/shape pairs the original relative verbs correspond to `by` commands.
fn path_commands<'a>(tokens: impl Iterator<Item = &'a str>, absolute: bool,
    mut emit: impl FnMut(char, &[f64]) -> Option<()>) -> Option<()> {
    let mut tokens = tokens.peekable();
    if !tokens.peek()?.eq_ignore_ascii_case("m") { return None; }
    let (mut current, mut start) = ([0.0; 2], [0.0; 2]);
    while let Some(command) = tokens.next() {
        let cmd = command.chars().next()?;
        let relative = cmd.is_ascii_lowercase();
        let mut op = cmd.to_ascii_uppercase();
        let count = match op {
            'Z' => {
                current = start;
                emit('Z', &[])?;
                continue;
            }
            'H' | 'V' => 1,
            'M' | 'L' | 'T' => 2,
            'S' | 'Q' => 4,
            'C' => 6,
            'A' => 7,
            _ => return None,
        };
        loop {
            let mut end = current;
            let mut args = [0.0; 7];
            for (j, arg) in args[..count].iter_mut().enumerate() {
                let mut n = tokens.next()?.parse::<f64>().ok()?;
                *arg = n;
                if op != 'A' || j >= 5 {
                    let axis = match op { 'V' => 1, 'A' => j - 5, _ => j % 2 };
                    if relative { n += current[axis]; }
                    end[axis] = n;
                } else if (j == 3 || j == 4) && n != 0.0 && n != 1.0 {
                    return None;
                }
                if !n.is_finite() { return None; }
                if absolute { *arg = n; }
            }
            emit(if relative && !absolute { op.to_ascii_lowercase() } else { op }, &args[..count])?;
            current = end;
            if op == 'M' {
                start = end;
                op = 'L';
            }
            if tokens.peek().is_none_or(|t| t.starts_with(|c: char| c.is_ascii_alphabetic())) { break; }
        }
    }
    Some(())
}

fn absolute_path<'a>(tokens: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut out = String::new();
    path_commands(tokens, true, |op, args| {
        if !out.is_empty() { out.push(' '); }
        out.push(op);
        for n in args { write!(out, " {n}").ok()?; }
        Some(())
    })?;
    Some(out)
}

/// The fill rule and SVG data string of a `path()` function.
fn path_parts(args: &[Token]) -> Option<(bool, &str)> {
    let mut parts = crate::values::components(args);
    let first = parts.next()?;
    let (even, data) = if ident_in(first, &["nonzero", "evenodd"]) {
        let [Token::Comma] = parts.next()? else { return None };
        (ident_in(first, &["evenodd"]), parts.next()?)
    } else { (false, first) };
    let [Token::String(raw)] = data else { return None };
    parts.next().is_none().then_some((even, raw.as_str()))
}

/// Convert the SVG command list to the corresponding computed shape() arguments.
pub(crate) fn path_as_shape(args: &[Token]) -> Option<Vec<Token>> {
    let (even, path) = path_parts(args)?;
    let mut out = String::new();
    path_commands(path.split_ascii_whitespace(), false, |op, args| {
        let d = if op.is_ascii_lowercase() { "by" } else { "to" };
        if out.is_empty() {
            if even { out.push_str("evenodd "); }
            let [x, y] = args else { return None };
            write!(out, "from {x}px {y}px").ok()?;
            return Some(());
        }
        out.push_str(", ");
        match (op.to_ascii_uppercase(), args) {
            ('Z', []) => out.push_str("close"),
            ('M', [x, y]) => write!(out, "move {d} {x}px {y}px").ok()?,
            ('L', [x, y]) => write!(out, "line {d} {x}px {y}px").ok()?,
            ('H', [x]) => write!(out, "hline {d} {x}px").ok()?,
            ('V', [y]) => write!(out, "vline {d} {y}px").ok()?,
            ('T', [x, y]) => write!(out, "smooth {d} {x}px {y}px").ok()?,
            ('Q' | 'S', [u, v, x, y]) => {
                let name = if op.eq_ignore_ascii_case(&'S') { "smooth" } else { "curve" };
                write!(out, "{name} {d} {x}px {y}px with {u}px {v}px").ok()?;
            }
            ('C', [u, v, a, b, x, y]) => write!(out, "curve {d} {x}px {y}px with {u}px {v}px / {a}px {b}px").ok()?,
            ('A', [rx, ry, angle, large, cw, x, y]) => {
                write!(out, "arc {d} {x}px {y}px of {rx}px {ry}px").ok()?;
                if *cw != 0. { out.push_str(" cw"); }
                if *large != 0. { out.push_str(" large"); }
                if *angle != 0. { write!(out, " rotate {angle}deg").ok()?; }
            }
            _ => return None,
        }
        Some(())
    })?;
    Some(crate::tokenize(&out))
}

/// An arc with different endpoints uses the positive flag throughout the open interval.
pub(crate) fn arc_flag(a: bool, b: bool, p: f32) -> bool {
    (p < 1. && a) || (p > 0. && b)
}

/// Both path endpoints normalize to absolute coordinates before pairing.
pub(crate) fn mix_path(a: &[Token], b: &[Token], p: f32) -> Option<String> {
    let ((even, x), (other, y)) = (path_parts(a)?, path_parts(b)?);
    if even != other { return None; }
    let x = absolute_path(x.split_ascii_whitespace())?;
    let y = absolute_path(y.split_ascii_whitespace())?;
    let mut y = y.split_ascii_whitespace();
    let mut arc = None;
    let mut out = Vec::new();
    for u in x.split_ascii_whitespace() {
        let v = y.next()?;
        if u.starts_with(|c: char| c.is_ascii_alphabetic()) {
            if u != v { return None; }
            arc = (u == "A").then_some(0);
            out.push(u.to_owned());
        } else {
            let n = if matches!(arc, Some(3 | 4)) {
                if arc_flag(u == "1", v == "1", p) { "1".to_owned() } else { "0".to_owned() }
            } else {
                crate::cssom_serialize::num(crate::anim_lerp::lerp(u.parse().ok()?, v.parse().ok()?, p))
            };
            out.push(n);
            arc = arc.map(|i| i + 1);
        }
    }
    if y.next().is_some() { return None; }
    let prefix = if even { "evenodd, " } else { "" };
    Some(format!("path({prefix}\"{}\")", out.join(" ")))
}

/// Parses & serializes CSS `path([<fill-rule>,]? <string>)`.
pub(crate) fn parse_path_fn(args: &[Token], computed: bool) -> Option<String> {
    let (even_odd, raw) = path_parts(args)?;
    let canon = canonicalize_svg_path(raw, computed)?;
    let quoted = quoted_string(&canon);
    if even_odd {
        Some(format!("path(evenodd, {quoted})"))
    } else {
        Some(format!("path({quoted})"))
    }
}

/// Parses & serializes CSS Shapes 2 `shape([<fill-rule>]? from <coord-pair>, <shape-command>#)`.
pub(crate) fn parse_shape_fn(args: &[Token], ctx: &LengthCtx, computed: bool) -> Option<String> {
    let parts = split_commas(args);
    if parts.len() < 2 {
        return None;
    }
    let ser_coord = |c: &[Token]| -> Option<String> {
        if computed {
            Some(lp_computed(&parse_length_percentage(c, ctx)?))
        } else {
            // Validate length-percentage syntax first.
            parse_length_percentage(c, ctx)?;
            ser_lp(c)
        }
    };
    let ser_ang = |c: &[Token]| -> Option<(String, bool)> {
        let deg = parse_angle_ctx(c, ctx)?;
        let is_zero = deg == 0.0;
        let s = if computed {
            format!("{}deg", fmt_f32(deg))
        } else if let Some(m) = serialize_math_fn(c) {
            m
        } else if let [Token::Dimension { value, unit, .. }] = c {
            format!("{}{}", fmt_f32(*value), unit.to_ascii_lowercase())
        } else {
            return None;
        };
        Some((s, is_zero))
    };

    let position = |parts: &[&[Token]]| -> Option<String> {
        let p = crate::bg_parse::parse_position(parts, ctx, false)?;
        if computed { Some(format!("{} {}", lp_computed(&p.x), lp_computed(&p.y))) }
        else { ser_position(parts, false) }
    };
    let head = split_components(parts[0]);
    let (even_odd, start) = match head.as_slice() {
        [from, pos @ ..] if ident_in(from, &["from"]) => (false, pos),
        [rule, from, pos @ ..] if ident_in(rule, &["nonzero", "evenodd"]) && ident_in(from, &["from"]) =>
            (ident_in(rule, &["evenodd"]), pos),
        _ => return None,
    };
    let mut out = Vec::with_capacity(parts.len());
    let prefix = if even_odd { "evenodd " } else { "" };
    out.push(format!("{prefix}from {}", position(start)?));

    for seg in &parts[1..] {
        let c = split_components(seg);
        let cmd = comp_ident(*c.first()?)?.to_ascii_lowercase();
        let dir_kw = |t: &[Token]| -> Option<&'static str> {
            let w = comp_ident(t)?;
            if w.eq_ignore_ascii_case("to") { Some("to") } else if w.eq_ignore_ascii_case("by") { Some("by") } else { None }
        };
        let seg_s = match cmd.as_str() {
            "close" if c.len() == 1 => "close".to_owned(),
            "move" | "line" => {
                let [_, d, x, y] = c.as_slice() else { return None };
                format!("{cmd} {} {} {}", dir_kw(d)?, ser_coord(x)?, ser_coord(y)?)
            }
            "hline" | "vline" => {
                let [_, d, v] = c.as_slice() else { return None };
                let direction = dir_kw(d)?;
                // CSS Shapes 2 §3.2.1: `to` also takes a side keyword of the line's axis.
                let sides: &[&str] = if cmd == "hline" {
                    &["left", "center", "right", "x-start", "x-end"]
                } else {
                    &["top", "center", "bottom", "y-start", "y-end"]
                };
                let side = comp_ident(v).filter(|_| direction == "to")
                    .and_then(|w| sides.iter().find(|k| w.eq_ignore_ascii_case(k)));
                let target = match side {
                    Some(side) if computed => match *side {
                        "center" => "50%",
                        "left" | "top" | "x-start" | "y-start" => "0%",
                        _ => "100%",
                    }.to_owned(),
                    Some(side) => (*side).to_owned(),
                    None => ser_coord(v)?,
                };
                format!("{cmd} {direction} {target}")
            }
            "curve" | "smooth" => {
                let [_, d, tail @ ..] = c.as_slice() else { return None };
                let direction = dir_kw(d)?;
                let pair = |xy: &[&[Token]]| -> Option<String> {
                    if direction == "to" { return position(xy); }
                    let [x, y] = xy else { return None };
                    Some(format!("{} {}", ser_coord(x)?, ser_coord(y)?))
                };
                let with = tail.iter().position(|w| ident_in(w, &["with"]));
                let endpoint = pair(&tail[..with.unwrap_or(tail.len())])?;
                let mut value = format!("{cmd} {direction} {endpoint}");
                if let Some(with) = with {
                    let controls = &tail[with + 1..];
                    let mut points = controls.split(|c| matches!(*c, [Token::Delim('/')]));
                    let control = |v: &[&[Token]]| -> Option<String> {
                        let (coords, base) = match v {
                            [coords @ .., from, base] if ident_in(from, &["from"]) => {
                                let name = comp_ident(base)?.to_ascii_lowercase();
                                if !matches!(name.as_str(), "start" | "end" | "origin") { return None; }
                                (coords, Some(name))
                            }
                            _ => (v, None),
                        };
                        let mut text = pair(coords)?;
                        if let Some(base) = base.filter(|b| b != if direction == "to" { "origin" } else { "start" }) {
                            text.push_str(&format!(" from {base}"));
                        }
                        Some(text)
                    };
                    value.push_str(&format!(" with {}", control(points.next()?)?));
                    if let Some(second) = points.next() {
                        if cmd == "smooth" || points.next().is_some() { return None; }
                        value.push_str(&format!(" / {}", control(second)?));
                    }
                } else if cmd == "curve" { return None; }
                value
            }
            "arc" => {
                let of = c.iter().position(|w| ident_in(w, &["of"])).filter(|i| *i >= 3)?;
                let [_, d, target @ ..] = &c[..of] else { return None };
                let rest = &c[of + 1..];
                let dk = dir_kw(d)?;
                // `to` takes a <position>, `by` a coordinate pair.
                let target = match (dk, target) {
                    ("by", [x, y]) => format!("{} {}", ser_coord(x)?, ser_coord(y)?),
                    ("to", _) => position(target)?,
                    _ => return None,
                };
                let mut idx = 0;
                let rx = rest.get(idx).and_then(|t| ser_coord(t))?;
                idx += 1;
                let ry = if let Some(t) = rest.get(idx).and_then(|t| ser_coord(t)) {
                    idx += 1;
                    Some(t)
                } else {
                    None
                };
                let (mut sweep, mut size, mut rot) = (None::<bool>, None::<bool>, None::<(String, bool)>);
                while idx < rest.len() {
                    let w = comp_ident(rest[idx])?.to_ascii_lowercase();
                    match w.as_str() {
                        "cw" if sweep.is_none() => { sweep = Some(true); idx += 1; }
                        "ccw" if sweep.is_none() => { sweep = Some(false); idx += 1; }
                        "large" if size.is_none() => { size = Some(true); idx += 1; }
                        "small" if size.is_none() => { size = Some(false); idx += 1; }
                        "rotate" if rot.is_none() => {
                            let ang = *rest.get(idx + 1)?;
                            rot = Some(ser_ang(ang)?);
                            idx += 2;
                        }
                        _ => return None,
                    }
                }
                let mut s = format!("arc {dk} {target} of {rx}");
                if let Some(ry_s) = ry {
                    s.push(' ');
                    s.push_str(&ry_s);
                }
                if sweep == Some(true) { s.push_str(" cw"); }
                if size == Some(true) { s.push_str(" large"); }
                if let Some((rs, is_zero)) = rot {
                    if !is_zero {
                        s.push_str(" rotate ");
                        s.push_str(&rs);
                    }
                }
                s
            }
            _ => return None,
        };
        out.push(seg_s);
    }
    Some(format!("shape({})", out.join(", ")))
}

/// A geometry box alone is a clip source. With a basic shape it selects
/// the reference box, and the default border box is omitted from CSSOM.
pub(crate) enum ClipSource<'a> {
    None,
    Reference(String),
    Shape { name: &'a str, args: &'a [Token], reference_box: Option<&'static str> },
}

pub(crate) fn clip_source(tokens: &[Token]) -> Option<ClipSource<'_>> {
    if ident_in(tokens, &["none"]) { return Some(ClipSource::None); }
    let mut parts = components(tokens);
    let first = parts.next()?;
    let (shape, reference_box) = if let Some(second) = parts.next() {
        if parts.next().is_some() { return None; }
        if let Some(b) = geometry_box_kw(second) {
            (first, Some(b))
        } else {
            (second, Some(geometry_box_kw(first)?))
        }
    } else {
        if let Some(css) = crate::url_mod::plain_url_css(first).or_else(|| geometry_box_kw(first).map(str::to_owned)) {
            return Some(ClipSource::Reference(css));
        }
        (first, None)
    };
    let (name, args) = comp_function(shape)?;
    let reference_box = reference_box.filter(|b| *b != "border-box");
    Some(ClipSource::Shape { name, args, reference_box })
}

/// Optional polygon prelude: a fill rule, a rounding radius, or both.
/// Leave radius validation to the specified and computed value parsers.
pub(crate) fn polygon_parts(args: &[Token]) -> (bool, Option<&[Token]>, Vec<&[Token]>) {
    let mut parts = split_commas(args);
    let head = split_components(parts[0]);
    let rule = |v: &[Token]| ident_in(v, &["nonzero", "evenodd"]);
    let (even_odd, radius) = match head.as_slice() {
        [w] if rule(w) => (ident_in(w, &["evenodd"]), None),
        [keyword, len] if ident_in(keyword, &["round"]) => (false, Some(*len)),
        [w, keyword, len] if rule(w) && ident_in(keyword, &["round"]) => (ident_in(w, &["evenodd"]), Some(*len)),
        _ => return (false, None, parts),
    };
    parts.remove(0);
    (even_odd, radius, parts)
}

pub(crate) fn polygon_point(tokens: &[Token]) -> Option<(&[Token], &[Token])> {
    let mut parts = components(tokens);
    let (x, y) = (parts.next()?, parts.next()?);
    parts.next().is_none().then_some((x, y))
}

/// Canonical specified-value serializer for `clip-path`.
pub(crate) fn ser_clip_path_specified(toks: &[Token]) -> Option<String> {
    let (name, args, reference_box) = match clip_source(toks)? {
        ClipSource::None => return Some("none".to_owned()),
        ClipSource::Reference(css) => return Some(css),
        ClipSource::Shape { name, args, reference_box } => (name, args, reference_box),
    };
    let lname = name.to_ascii_lowercase();
    let ctx = LengthCtx::default();
    let s = match lname.as_str() {
        "inset" | "xywh" | "rect" => {
            let inner = split_components(args);
            let round = inner.iter().position(|c| ident_in(c, &["round"]));
            let offsets = &inner[..round.unwrap_or(inner.len())];
            let head = if lname == "inset" {
                let values = offsets.iter().map(|c| ser_lp(c)).collect::<Option<Vec<_>>>()?;
                sides(expand_quad(&values)?)
            } else {
                let [a, b, c, d] = offsets else { return None };
                let edge = |c: &[Token]| {
                    if lname == "rect" && ident_in(c, &["auto"]) { Some("auto".to_owned()) } else { ser_lp(c) }
                };
                format!("{} {} {} {}", edge(a)?, edge(b)?, edge(c)?, edge(d)?)
            };
            let radii = match round {
                Some(i) => ser_round_specified(&inner[i + 1..], lname != "inset")?,
                None => None,
            };
            match radii {
                Some(rs) => format!("{lname}({head} round {rs})"),
                None => format!("{lname}({head})"),
            }
        }
        "circle" | "ellipse" => {
            let inner = split_components(args);
            let at = inner.iter().position(|c| ident_in(c, &["at"]));
            let radii = &inner[..at.unwrap_or(inner.len())];
            let mut parts = Vec::new();
            match (lname.as_str(), radii) {
                ("circle", [r]) if !ident_in(r, &["closest-side"]) => parts.push(ser_single_lp_or_kw(r)?),
                ("circle", _) | (_, []) => {}
                (_, [r]) if ident_in(r, &["closest-corner", "farthest-corner"]) => parts.push(ser_single_lp_or_kw(r)?),
                (_, [rx, ry]) => {
                    if !(ident_in(rx, &["closest-side"]) && ident_in(ry, &["closest-side"])) {
                        parts.push(ser_single_lp_or_kw(rx)?);
                        parts.push(ser_single_lp_or_kw(ry)?);
                    }
                }
                _ => return None,
            }
            if let Some(i) = at {
                parts.push(format!("at {}", ser_position(&inner[i + 1..], false)?));
            }
            format!("{lname}({})", parts.join(" "))
        }
        "polygon" => {
            let (even_odd, radius, parts) = polygon_parts(args);
            let mut prefix = if even_odd { "evenodd".to_owned() } else { String::new() };
            if let Some(len) = radius {
                parse_length(len, &ctx)?;
                let zero = matches!(len, [Token::Number { value, .. } | Token::Dimension { value, .. }] if *value == 0.0);
                if !zero {
                    if even_odd { prefix.push(' '); }
                    write!(prefix, "round {}", ser_lp(len)?).ok()?;
                }
            }
            if !prefix.is_empty() { prefix.push_str(", "); }
            let mut pts = Vec::with_capacity(parts.len());
            for p in parts {
                let (x, y) = polygon_point(p)?;
                pts.push(format!("{} {}", ser_lp(x)?, ser_lp(y)?));
            }
            format!("polygon({prefix}{})", pts.join(", "))
        }
        "path" => parse_path_fn(args, false)?,
        "shape" => parse_shape_fn(args, &ctx, false)?,
        _ => return None,
    };
    Some(match reference_box {
        Some(b) => format!("{s} {b}"),
        None => s,
    })
}

/// Computes the `ClipPath::Inset` geometry for standalone `clip-path: half-border-box`
/// (CSS Shapes 1: border-box inset by half each border width, radii reduced by half the
/// horizontal adjacent border width, clamped to zero).
pub(crate) fn resolve_half_border_box(bx: &mut crate::style::BoxStyle) {
    if !matches!(bx.fx.clip_path, crate::style::ClipPath::None) {
        return;
    }
    if bx.ext.as_ref().and_then(|e| e.extra(crate::style::PropId::ClipPath)) != Some("half-border-box") {
        return;
    }
    let bw = &bx.border_width;
    let edges = crate::style::Edges {
        top: LengthPercentage::Px(bw.top * 0.5),
        right: LengthPercentage::Px(bw.right * 0.5),
        bottom: LengthPercentage::Px(bw.bottom * 0.5),
        left: LengthPercentage::Px(bw.left * 0.5),
    };
    let h_adj = [bw.left * 0.5, bw.right * 0.5, bw.right * 0.5, bw.left * 0.5];
    let radii = std::array::from_fn(|i| match bx.paint.border_radius[i] {
        LengthPercentage::Px(r) => LengthPercentage::Px((r - h_adj[i]).max(0.0)),
        ref other => other.clone(),
    });
    bx.fx_mut().clip_path = crate::style::ClipPath::Inset { edges, radii };
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};
    use crate::{parse_inline_style, BackgroundImage, ComputedStyle, GradientShape, StyleEngine};
    use makepad_web_types::Color;

    #[test]
    fn polygon_prelude_and_reference_box_keep_their_own_defaults() {
        let engine = StyleEngine::new();
        let clip = |value: &str| {
            let decl = parse_inline_style(&format!("clip-path: {value}"));
            read(&engine.compute_style(El("div"), None, &decl, Default::default()), "clip-path")
        };
        for (input, expected) in [
            ("border-box polygon(nonzero round 0px, 1px 2px)", "polygon(1px 2px)"),
            ("polygon(evenodd, 1px 2px) margin-box", "polygon(evenodd, 1px 2px) margin-box"),
            ("margin-box polygon(evenodd round 3px, 1px 2px)", "polygon(evenodd round 3px, 1px 2px) margin-box"),
            ("border-box", "border-box"),
        ] {
            assert_eq!(super::ser_clip_path_specified(&crate::tokenize(input)).as_deref(), Some(expected));
            assert_eq!(clip(input), expected);
        }
        for bad in ["polygon(evenodd)", "polygon(round -1px, 0 0)", "polygon(0 1px 2px)", "url(a) fill-box"] {
            assert_eq!(clip(bad), "none", "{bad}");
        }
    }

    #[test]
    fn filter_image_function_and_shape_hline_vline_center() {
        let engine = StyleEngine::new();
        let style = |css: &str| -> ComputedStyle { engine.compute_style(El("div"), None, &parse_inline_style(css), Default::default()) };
        let filters = style("filter: opacity(30%) url(a) blur(2px) url(b)");
        assert_eq!(read(&filters, "filter"), r#"opacity(0.3) url("a") blur(2px) url("b")"#);
        let bg = |css: &str| {
            let s = style(&format!("background-image: {css}"));
            (s.box_style.paint.background_images.first().cloned().unwrap_or_default(), read(&s, "background-image"))
        };
        // The layer keeps the inner image; the computed value keeps the whole function.
        let (img, css) = bg("filter(url(a.png), blur(5px))");
        assert_eq!(img, BackgroundImage::Url("a.png".into()), "filter() paints its inner url");
        assert_eq!(css, "filter(url(\"a.png\"), blur(5px))");
        let (img, css) = bg("filter(\"b.png\", invert(1) opacity(50%))");
        assert_eq!(img, BackgroundImage::Url("b.png".into()), "a string names a url");
        assert_eq!(css, "filter(\"b.png\", invert(1) opacity(0.5))");
        let (img, _) = bg("filter(filter(linear-gradient(red, blue), blur(1px)), sepia(1))");
        assert!(matches!(img, BackgroundImage::Gradient(_)), "nested filter() unwraps to its gradient");
        let (img, _) = bg("filter(image-set(\"a.x\" type(\"image/x-unknown\")), blur(1px))");
        let BackgroundImage::Gradient(g) = img else { panic!("an empty inner image paints transparent") };
        assert_eq!((&g.shape, g.stops.len(), g.stops[0].color), (&GradientShape::Linear { angle_deg: 180.0 }, 1, Color::TRANSPARENT));
        for bad in ["filter(none, blur(1px))", "filter(url(a.png), none)", "filter(url(a.png))", "filter(url(a.png), bogus(1))"] {
            assert_eq!(bg(bad), (BackgroundImage::None, "none".into()), "{bad} is invalid");
        }
        // `hline`/`vline ... to` take a side keyword of their own axis.
        let clip = |css: &str| read(&style(&format!("clip-path: {css}")), "clip-path");
        assert_eq!(
            clip("shape(from 0 0, hline to center, vline to Y-END, hline to x-start, vline to top, close)"),
            "shape(from 0px 0px, hline to 50%, vline to 100%, hline to 0%, vline to 0%, close)",
        );
        for bad in ["shape(from 0 0, hline to top)", "shape(from 0 0, vline to left)", "shape(from 0 0, hline by center)"] {
            assert_eq!(clip(bad), "none", "{bad} is invalid");
        }
    }
}
