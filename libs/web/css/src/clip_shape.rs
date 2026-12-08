//! Extended `clip-path` parsing & serialization: CSS Shapes 1/2 `path()`,
//! `shape()`, `<geometry-box>` (including `half-border-box`), `url()`,
//! elliptical `inset(... round h / v)`, `xywh()`, `rect()`, 1-radius `ellipse()`,
//! and `polygon(round ...)`.
#![forbid(unsafe_code)]

use crate::bg_parse::url_value;
use crate::calc::{parse_angle_ctx, parse_length, parse_length_percentage};
use crate::calc_serialize::serialize_math_fn;
use crate::cssom_serialize::{lp_computed, sides};
use crate::cssom_specified::{ser_lp, ser_position, ser_single_lp_or_kw};
use crate::shorthand::ident_in;
use crate::tokenizer::{serialize, Token};
use crate::values::{comp_function, comp_ident, split_commas, split_components, LengthCtx, LengthPercentage};

pub(crate) const GEOMETRY_BOXES: &[&str] = &[
    "border-box", "padding-box", "content-box", "margin-box",
    "fill-box", "stroke-box", "view-box", "half-border-box",
];

pub(crate) fn geometry_box_kw(c: &[Token]) -> Option<&'static str> {
    let w = comp_ident(c)?;
    GEOMETRY_BOXES.iter().copied().find(|k| w.eq_ignore_ascii_case(k))
}

fn fmt_f32(v: f32) -> String {
    if v == 0.0 { "0".to_owned() } else { format!("{v}") }
}

fn ser_four(vals: &[String]) -> Option<String> {
    let [t, r, b, l] = match vals {
        [a] => [a.clone(), a.clone(), a.clone(), a.clone()],
        [a, b] => [a.clone(), b.clone(), a.clone(), b.clone()],
        [a, b, c] => [a.clone(), b.clone(), c.clone(), b.clone()],
        [a, b, c, d] => [a.clone(), b.clone(), c.clone(), d.clone()],
        _ => return None,
    };
    Some(sides([t, r, b, l]))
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
            if matches!(*c, [Token::Dimension { value, .. } | Token::Percentage(value)] if *value < 0.0) {
                return None;
            }
            let lp = parse_length_percentage(c, ctx)?;
            if matches!(lp, LengthPercentage::Px(v) | LengthPercentage::Percent(v) if v < 0.0) {
                return None;
            }
            lps.push(lp);
        }
        Some(match lps.as_slice() {
            [a] => [a.clone(), a.clone(), a.clone(), a.clone()],
            [a, b] => [a.clone(), b.clone(), a.clone(), b.clone()],
            [a, b, c] => [a.clone(), b.clone(), c.clone(), b.clone()],
            [a, b, c, d] => [a.clone(), b.clone(), c.clone(), d.clone()],
            _ => return None,
        })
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
    let hs = sides(std::array::from_fn(|i| lp_computed(&h[i])));
    match v {
        Some(vr) => {
            let vs = sides(std::array::from_fn(|i| lp_computed(&vr[i])));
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
        Some((ser_four(&vals)?, is_zero))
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
fn canonicalize_svg_path(raw: &str) -> Option<String> {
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
    saw_cmd.then(|| tokens.join(" "))
}

/// Parses & serializes CSS `path([<fill-rule>,]? <string>)`.
pub(crate) fn parse_path_fn(args: &[Token]) -> Option<String> {
    let parts = split_commas(args);
    let (even_odd, str_tok) = match parts.as_slice() {
        [s] => (false, split_components(s)),
        [r, s] => {
            let rc = split_components(r);
            let [w] = rc.as_slice() else { return None };
            if !ident_in(w, &["nonzero", "evenodd"]) {
                return None;
            }
            (ident_in(w, &["evenodd"]), split_components(s))
        }
        _ => return None,
    };
    let [[Token::String(raw)]] = str_tok.as_slice() else { return None };
    let canon = canonicalize_svg_path(raw)?;
    let quoted = serialize(&[Token::String(canon)]);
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
                let [_, d, x, y, of_kw, rest @ ..] = c.as_slice() else { return None };
                if !ident_in(of_kw, &["of"]) {
                    return None;
                }
                let dk = dir_kw(d)?;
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
                let mut s = format!("arc {dk} {} {} of {rx}", ser_coord(x)?, ser_coord(y)?);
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

/// Canonical specified-value serializer for `clip-path`.
pub(crate) fn ser_clip_path_specified(toks: &[Token]) -> Option<String> {
    if ident_in(toks, &["none"]) {
        return Some("none".to_owned());
    }
    let comps = split_components(toks);
    if let [one] = comps.as_slice() {
        if let Some(u) = url_value(one) {
            return Some(format!("url({})", serialize(&[Token::String(u.to_owned())])));
        }
        if let Some(g) = geometry_box_kw(one) {
            return Some(g.to_owned());
        }
    }
    let (shape, gbox) = match comps.as_slice() {
        [s] => (*s, None),
        [s, b] if geometry_box_kw(b).is_some() => (*s, geometry_box_kw(b)),
        [b, s] if geometry_box_kw(b).is_some() => (*s, geometry_box_kw(b)),
        _ => return None,
    };
    let (name, args) = comp_function(shape)?;
    let lname = name.to_ascii_lowercase();
    let ctx = LengthCtx::default();
    let s = match lname.as_str() {
        "inset" => {
            let inner = split_components(args);
            let round = inner.iter().position(|c| ident_in(c, &["round"]));
            let (off_c, rad_c) = match round {
                Some(i) => (&inner[..i], Some(&inner[i + 1..])),
                None => (inner.as_slice(), None),
            };
            let off_vals: Vec<String> = off_c.iter().map(|c| ser_lp(c)).collect::<Option<_>>()?;
            let off_s = ser_four(&off_vals)?;
            match rad_c {
                None => format!("inset({off_s})"),
                Some(rc) => match ser_round_specified(rc, false)? {
                    Some(rs) => format!("inset({off_s} round {rs})"),
                    None => format!("inset({off_s})"),
                },
            }
        }
        "xywh" => {
            let inner = split_components(args);
            let round = inner.iter().position(|c| ident_in(c, &["round"]));
            let (xywh_c, rad_c) = match round {
                Some(i) => (&inner[..i], Some(&inner[i + 1..])),
                None => (inner.as_slice(), None),
            };
            let [x, y, w, h] = xywh_c else { return None };
            let head = format!("{} {} {} {}", ser_lp(x)?, ser_lp(y)?, ser_lp(w)?, ser_lp(h)?);
            match rad_c {
                None => format!("xywh({head})"),
                Some(rc) => match ser_round_specified(rc, true)? {
                    Some(rs) => format!("xywh({head} round {rs})"),
                    None => format!("xywh({head})"),
                },
            }
        }
        "rect" => {
            let inner = split_components(args);
            let round = inner.iter().position(|c| ident_in(c, &["round"]));
            let (rect_c, rad_c) = match round {
                Some(i) => (&inner[..i], Some(&inner[i + 1..])),
                None => (inner.as_slice(), None),
            };
            let [t, r, b, l] = rect_c else { return None };
            let edge = |c: &[Token]| if ident_in(c, &["auto"]) { Some("auto".to_owned()) } else { ser_lp(c) };
            let head = format!("{} {} {} {}", edge(t)?, edge(r)?, edge(b)?, edge(l)?);
            match rad_c {
                None => format!("rect({head})"),
                Some(rc) => match ser_round_specified(rc, true)? {
                    Some(rs) => format!("rect({head} round {rs})"),
                    None => format!("rect({head})"),
                },
            }
        }
        "circle" => {
            let inner = split_components(args);
            let at = inner.iter().position(|c| ident_in(c, &["at"]));
            let (rad_c, pos_c) = match at { Some(i) => (&inner[..i], Some(&inner[i + 1..])), None => (inner.as_slice(), None) };
            let mut parts = Vec::new();
            if let [r] = rad_c {
                if !ident_in(r, &["closest-side"]) {
                    parts.push(ser_single_lp_or_kw(r)?);
                }
            }
            if let Some(pc) = pos_c {
                parts.push(format!("at {}", ser_position(pc, false)?));
            }
            format!("circle({})", parts.join(" "))
        }
        "ellipse" => {
            let inner = split_components(args);
            let at = inner.iter().position(|c| ident_in(c, &["at"]));
            let (rad_c, pos_c) = match at { Some(i) => (&inner[..i], Some(&inner[i + 1..])), None => (inner.as_slice(), None) };
            let mut parts = Vec::new();
            match rad_c {
                [] => {}
                [rx] => {
                    if !ident_in(rx, &["closest-side"]) {
                        parts.push(ser_single_lp_or_kw(rx)?);
                    }
                }
                [rx, ry] => {
                    if !(ident_in(rx, &["closest-side"]) && ident_in(ry, &["closest-side"])) {
                        parts.push(ser_single_lp_or_kw(rx)?);
                        parts.push(ser_single_lp_or_kw(ry)?);
                    }
                }
                _ => return None,
            }
            if let Some(pc) = pos_c {
                parts.push(format!("at {}", ser_position(pc, false)?));
            }
            format!("ellipse({})", parts.join(" "))
        }
        "polygon" => {
            let mut parts = split_commas(args);
            let mut prefix = String::new();
            if let Some(first) = parts.first() {
                let fc = split_components(first);
                let is_zero_len = |tok: &[Token]| {
                    matches!(tok, [Token::Number { value, .. }] | [Token::Dimension { value, .. }] if *value == 0.0)
                };
                match fc.as_slice() {
                    [w] if ident_in(w, &["nonzero", "evenodd"]) => {
                        if ident_in(w, &["evenodd"]) { prefix.push_str("evenodd, "); }
                        parts.remove(0);
                    }
                    [kr, len] if ident_in(kr, &["round"]) => {
                        parse_length(len, &ctx)?;
                        if !is_zero_len(len) {
                            prefix.push_str(&format!("round {}, ", ser_lp(len)?));
                        }
                        parts.remove(0);
                    }
                    [w, kr, len] if ident_in(w, &["nonzero", "evenodd"]) && ident_in(kr, &["round"]) => {
                        parse_length(len, &ctx)?;
                        let eo = ident_in(w, &["evenodd"]);
                        let keep_r = !is_zero_len(len);
                        match (eo, keep_r) {
                            (true, true) => prefix.push_str(&format!("evenodd round {}, ", ser_lp(len)?)),
                            (true, false) => prefix.push_str("evenodd, "),
                            (false, true) => prefix.push_str(&format!("round {}, ", ser_lp(len)?)),
                            (false, false) => {}
                        }
                        parts.remove(0);
                    }
                    _ => {}
                }
            }
            let mut pts = Vec::new();
            for p in parts {
                let [x, y] = split_components(p)[..] else { return None };
                pts.push(format!("{} {}", ser_lp(x)?, ser_lp(y)?));
            }
            format!("polygon({prefix}{})", pts.join(", "))
        }
        "path" => parse_path_fn(args)?,
        "shape" => parse_shape_fn(args, &ctx, false)?,
        _ => return None,
    };
    Some(match gbox {
        Some(b) if b != "border-box" => format!("{s} {b}"),
        _ => s,
    })
}

/// Computes the `ClipPath::Inset` geometry for standalone `clip-path: half-border-box`
/// (CSS Shapes 1: border-box inset by half each border width, radii reduced by half the
/// horizontal adjacent border width, clamped to zero).
pub(crate) fn resolve_half_border_box(bx: &mut crate::style::BoxStyle) {
    if !matches!(bx.clip_path, crate::style::ClipPath::None) {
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
    let radii = std::array::from_fn(|i| match bx.border_radius[i] {
        LengthPercentage::Px(r) => LengthPercentage::Px((r - h_adj[i]).max(0.0)),
        ref other => other.clone(),
    });
    bx.clip_path = crate::style::ClipPath::Inset { edges, radii };
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};
    use crate::{parse_inline_style, BackgroundImage, ComputedStyle, GradientShape, StyleEngine};
    use makepad_web_types::Color;

    #[test]
    fn filter_image_function_and_shape_hline_vline_center() {
        let engine = StyleEngine::new();
        let style = |css: &str| -> ComputedStyle { engine.compute_style(El("div"), None, &parse_inline_style(css), Default::default()) };
        let bg = |css: &str| {
            let s = style(&format!("background-image: {css}"));
            (s.box_style.background_images.first().cloned().unwrap_or_default(), read(&s, "background-image"))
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
            "shape(from 0px 0px, hline to center, vline to y-end, hline to x-start, vline to top, close)",
        );
        for bad in ["shape(from 0 0, hline to top)", "shape(from 0 0, vline to left)", "shape(from 0 0, hline by center)"] {
            assert_eq!(clip(bad), "none", "{bad} is invalid");
        }
    }
}
