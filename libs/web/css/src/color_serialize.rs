//! CSS Color 4/5 specified-value canonical serialization for `CSSStyleDeclaration`
//! (`get_inline_property`), preserving `calc()` expressions, `color-mix()`,
//! relative color syntax (`from <color>`), `alpha()`, `contrast-color()`, and
//! `light-dark()`.
#![forbid(unsafe_code)]

use crate::color::{is_system_color_name, ColorCtx};
use crate::color_rcs::{contains_currentcolor, fmt_c4, parse_parsed_color};
use crate::shorthand::trim;
use crate::tokenizer::{block_end, Token};
use crate::values::{comp_function, comp_ident, split_commas, split_components};
use makepad_web_types::Color;

/// Canonical CSS Color 4/5 specified-value serialization for `get_inline_property`.
pub(crate) fn serialize_specified_color(tokens: &[Token]) -> Option<String> {
    let toks = trim(tokens);
    let comps = split_components(toks);
    let [one] = comps.as_slice() else { return None };
    serialize_specified_one(one)
}

fn serialize_specified_one(one: &[Token]) -> Option<String> {
    if let [Token::Ident(name)] = one {
        let lower = name.to_ascii_lowercase();
        if lower == "currentcolor" || lower == "transparent" || is_system_color_name(&lower)
            || crate::color::NAMED_COLORS.binary_search_by_key(&lower.as_str(), |(n, _)| *n).is_ok()
        {
            return Some(lower);
        }
        return None;
    }
    if let Some((fn_name, args)) = comp_function(one) {
        let lname = fn_name.to_ascii_lowercase();
        if lname == "light-dark" {
            let parts = split_commas(args);
            let [a, b] = parts.as_slice() else { return None };
            let sa = serialize_specified_color(a)?;
            let sb = serialize_specified_color(b)?;
            return Some(format!("light-dark({sa}, {sb})"));
        }
        if lname == "contrast-color" {
            let inner = serialize_specified_color(args)?;
            return Some(format!("contrast-color({inner})"));
        }
        if lname == "color-layers" {
            let (mode, layers) = crate::color_mix::layer_args(args)?;
            let mut out = Vec::new();
            if mode != makepad_web_types::BlendMode::Normal {
                out.push(crate::cssom_serialize::keyword(mode));
            }
            for layer in layers { out.push(serialize_specified_color(layer)?); }
            return Some(format!("color-layers({})", out.join(", ")));
        }
        if lname == "color-mix" {
            return serialize_specified_color_mix(args);
        }
        if lname == "alpha" {
            return serialize_specified_relative("alpha", args);
        }
        let comps = split_components(args);
        if comps.first().is_some_and(|w| comp_ident(w).is_some_and(|s| s.eq_ignore_ascii_case("from"))) {
            return serialize_specified_relative(&lname, args);
        }
        // Preserve `calc(...)` arguments in modern color functions and relative-unit legacy functions.
        if matches!(lname.as_str(), "lab" | "lch" | "oklab" | "oklch" | "color") && has_math_fn(args) {
            return serialize_specified_modern_calc(&lname, &comps);
        }
        if matches!(lname.as_str(), "rgb" | "rgba" | "hsl" | "hsla" | "hwb") && has_relative_calc_unit(args) {
            return serialize_specified_legacy_calc(&lname, args);
        }
    }
    if contains_currentcolor(one) || has_relative_calc_unit(one) {
        return None;
    }
    let parsed = parse_parsed_color(one, ColorCtx { current: Color::BLACK, dark_mode: false })?;
    Some(parsed.serialize_computed())
}

fn has_math_fn(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Function(n) if crate::calc::is_math_function(n)))
}

fn serialize_specified_modern_calc(lname: &str, comps: &[&[Token]]) -> Option<String> {
    let (prefix, rest) = if lname == "color" {
        let mut sp = comp_ident(*comps.first()?)?.to_ascii_lowercase();
        if sp == "xyz" { sp = "xyz-d65".to_owned(); }
        (format!("color({sp} "), &comps[1..])
    } else {
        (format!("{lname}("), comps)
    };
    let (c0, c1, c2, alpha_tok) = match rest {
        [a, b, c] => (*a, *b, *c, None),
        [a, b, c, slash, al] if matches!(*slash, [Token::Delim('/')]) => (*a, *b, *c, Some(*al)),
        _ => return None,
    };
    let clean = |v: f32| format!("{v}").parse::<f64>().unwrap_or(f64::from(v));
    let ser = |tok: &[Token], pct_scale: Option<f64>, clamp: Option<(f64, f64)>, is_hue: bool| -> Option<String> {
        if let Some(s) = crate::calc_serialize::serialize_math_fn(tok) {
            return Some(s);
        }
        if comp_ident(tok).is_some_and(|w| w.eq_ignore_ascii_case("none")) {
            return Some("none".to_owned());
        }
        let val = match tok {
            [Token::Number { value, .. }] => clean(*value),
            [Token::Percentage(p)] if pct_scale.is_some() => clean(*p) * pct_scale.unwrap() / 100.0,
            [Token::Dimension { value, unit, .. }] if is_hue => crate::calc::angle_degrees_f64(clean(*value), unit)?,
            _ => return None,
        };
        let val = if is_hue {
            val.rem_euclid(360.0)
        } else if let Some((lo, hi)) = clamp {
            val.clamp(lo, hi)
        } else {
            val
        };
        Some(fmt_c4(val))
    };
    let (s0, s1, s2) = match lname {
        "color" => (
            ser(c0, Some(1.0), None, false)?,
            ser(c1, Some(1.0), None, false)?,
            ser(c2, Some(1.0), None, false)?,
        ),
        "lab" => (
            ser(c0, Some(100.0), Some((0.0, 100.0)), false)?,
            ser(c1, Some(125.0), None, false)?,
            ser(c2, Some(125.0), None, false)?,
        ),
        "lch" => (
            ser(c0, Some(100.0), Some((0.0, 100.0)), false)?,
            ser(c1, Some(150.0), Some((0.0, f64::INFINITY)), false)?,
            ser(c2, None, None, true)?,
        ),
        "oklab" => (
            ser(c0, Some(1.0), Some((0.0, 1.0)), false)?,
            ser(c1, Some(0.4), None, false)?,
            ser(c2, Some(0.4), None, false)?,
        ),
        "oklch" => (
            ser(c0, Some(1.0), Some((0.0, 1.0)), false)?,
            ser(c1, Some(0.4), Some((0.0, f64::INFINITY)), false)?,
            ser(c2, None, None, true)?,
        ),
        _ => return None,
    };
    let alpha_part = match alpha_tok {
        None => String::new(),
        Some(a) => {
            if let Some(s) = crate::calc_serialize::serialize_math_fn(a) {
                format!(" / {s}")
            } else if comp_ident(a).is_some_and(|w| w.eq_ignore_ascii_case("none")) {
                " / none".to_owned()
            } else {
                let v = match a {
                    [Token::Number { value, .. }] => clean(*value).clamp(0.0, 1.0),
                    [Token::Percentage(p)] => (clean(*p) / 100.0).clamp(0.0, 1.0),
                    _ => return None,
                };
                if (v - 1.0).abs() <= 1e-6 { String::new() } else { format!(" / {}", fmt_c4(v)) }
            }
        }
    };
    Some(format!("{prefix}{s0} {s1} {s2}{alpha_part})"))
}

fn serialize_specified_color_mix(args: &[Token]) -> Option<String> {
    let parts = split_commas(args);
    if parts.is_empty() {
        return None;
    }
    let first_comps = split_components(parts[0]);
    let has_in = first_comps.first().is_some_and(|w| comp_ident(w).is_some_and(|s| s.eq_ignore_ascii_case("in")));
    let (space, hue_part, stop_parts) = if has_in {
        if parts.len() < 2 {
            return None;
        }
        let [_, name, hue_method @ ..] = first_comps.as_slice() else { return None };
        let mut space = comp_ident(name)?.to_ascii_lowercase();
        if space == "xyz" { space = "xyz-d65".to_owned(); }
        let hue_part = match hue_method {
            [] => String::new(),
            [m, h] if comp_ident(h)?.eq_ignore_ascii_case("hue") => {
                let m = comp_ident(m)?.to_ascii_lowercase();
                if m == "shorter" { String::new() } else { format!(" {m} hue") }
            }
            _ => return None,
        };
        (space, hue_part, &parts[1..])
    } else {
        ("oklab".to_owned(), String::new(), parts.as_slice())
    };
    let mut items: Vec<(String, Option<String>, Option<f64>)> = Vec::with_capacity(stop_parts.len());
    for p in stop_parts {
        let comps = split_components(p);
        let pct_str = |tok: &[Token]| -> Option<(String, Option<f64>)> {
            match tok {
                [Token::Percentage(v)] => Some((format!("{}%", fmt_c4(f64::from(*v))), Some(f64::from(*v)))),
                [Token::Function(_), ..] => {
                    let s = if !has_relative_calc_unit(tok) {
                        match crate::calc::parse_calc(tok, &crate::values::LengthCtx::default()) {
                            Some(crate::calc::CalcVal::Node(n, crate::calc::CalcUnit::Percent, _)) => {
                                format!("calc({}%)", fmt_c4(f64::from(n.resolve(100.0))))
                            }
                            _ => crate::calc_serialize::serialize_math_fn(tok)?,
                        }
                    } else {
                        crate::calc_serialize::serialize_math_fn(tok)?
                    };
                    Some((s, None))
                }
                _ => None,
            }
        };
        let (col_tok, pct_opt) = match comps.as_slice() {
            [c] => (*c, None),
            [a, b] => {
                if let Some(p) = pct_str(b) {
                    (*a, Some(p))
                } else if let Some(p) = pct_str(a) {
                    (*b, Some(p))
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        let col_s = serialize_specified_one(col_tok)?;
        let (ps, pv) = match pct_opt {
            Some((s, v)) => (Some(s), v),
            None => (None, None),
        };
        items.push((col_s, ps, pv));
    }
    let has_calc_pct = items.iter().any(|(_, ps, pv)| ps.is_some() && pv.is_none());
    if !has_calc_pct && !items.is_empty() {
        let explicit_sum: f64 = items.iter().filter_map(|(_, _, v)| *v).sum();
        let omitted = items.iter().filter(|(_, _, v)| v.is_none()).count();
        if omitted > 0 {
            let def = ((100.0 - explicit_sum).max(0.0)) / omitted as f64;
            for item in &mut items {
                if item.2.is_none() {
                    item.2 = Some(def);
                    item.1 = Some(format!("{}%", fmt_c4(def)));
                }
            }
        }
        if let Some(first) = items[0].2 {
            let all_equal = items.iter().all(|(_, _, v)| v.is_some_and(|x| (x - first).abs() < 1e-6));
            if all_equal && first * items.len() as f64 >= 100.0 - 1e-6 {
                for item in &mut items {
                    item.1 = None;
                }
            }
        }
    }
    let joined: Vec<String> = items
        .into_iter()
        .map(|(c, p, _)| match p { Some(p) => format!("{c} {p}"), None => c })
        .collect();
    if has_in && !(space == "oklab" && hue_part.is_empty()) {
        Some(format!("color-mix(in {space}{hue_part}, {})", joined.join(", ")))
    } else {
        Some(format!("color-mix({})", joined.join(", ")))
    }
}

fn serialize_specified_legacy_calc(lname: &str, args: &[Token]) -> Option<String> {
    let canon = match lname {
        "rgba" => "rgb",
        "hsla" => "hsl",
        other => other,
    };
    let clean = |v: f32| format!("{v}").parse::<f64>().unwrap_or(f64::from(v));
    let parts = split_commas(args);
    let (c0, c1, c2, alpha_tok): (&[Token], &[Token], &[Token], Option<&[Token]>) = if parts.len() > 1 {
        if canon == "hwb" {
            return None;
        }
        match parts.as_slice() {
            [a, b, c] => (trim(a), trim(b), trim(c), None),
            [a, b, c, al] => (trim(a), trim(b), trim(c), Some(trim(al))),
            _ => return None,
        }
    } else {
        let comps = split_components(args);
        match comps.as_slice() {
            [a, b, c] => (*a, *b, *c, None),
            [a, b, c, slash, al] if matches!(*slash, [Token::Delim('/')]) => (*a, *b, *c, Some(*al)),
            _ => return None,
        }
    };
    let ser = |tok: &[Token], pct_scale: Option<f64>, clamp: Option<(f64, f64)>, is_hue: bool| -> Option<String> {
        if let Some(s) = crate::calc_serialize::serialize_math_fn(tok) {
            return Some(s);
        }
        if comp_ident(tok).is_some_and(|w| w.eq_ignore_ascii_case("none")) {
            return Some("none".to_owned());
        }
        let val = match tok {
            [Token::Number { value, .. }] => clean(*value),
            [Token::Percentage(p)] if pct_scale.is_some() => clean(*p) * pct_scale.unwrap() / 100.0,
            [Token::Dimension { value, unit, .. }] if is_hue => crate::calc::angle_degrees_f64(clean(*value), unit)?,
            _ => return None,
        };
        let val = if is_hue {
            if val.is_finite() { val.rem_euclid(360.0) } else { 0.0 }
        } else if let Some((lo, hi)) = clamp {
            val.clamp(lo, hi)
        } else {
            val
        };
        Some(fmt_c4(val))
    };
    let (s0, s1, s2) = match canon {
        "rgb" => (
            ser(c0, Some(255.0), Some((0.0, 255.0)), false)?,
            ser(c1, Some(255.0), Some((0.0, 255.0)), false)?,
            ser(c2, Some(255.0), Some((0.0, 255.0)), false)?,
        ),
        "hsl" => (ser(c0, None, None, true)?, ser(c1, Some(100.0), Some((0.0, f64::INFINITY)), false)?, ser(c2, Some(100.0), None, false)?),
        "hwb" => (ser(c0, None, None, true)?, ser(c1, Some(100.0), None, false)?, ser(c2, Some(100.0), None, false)?),
        _ => return None,
    };
    let alpha_part = match alpha_tok {
        None => String::new(),
        Some(a) => {
            if let Some(s) = crate::calc_serialize::serialize_math_fn(a) {
                format!(" / {s}")
            } else if comp_ident(a).is_some_and(|w| w.eq_ignore_ascii_case("none")) {
                " / none".to_owned()
            } else {
                let v = match a {
                    [Token::Number { value, .. }] => clean(*value).clamp(0.0, 1.0),
                    [Token::Percentage(p)] => (clean(*p) / 100.0).clamp(0.0, 1.0),
                    _ => return None,
                };
                if (v - 1.0).abs() <= 1e-6 { String::new() } else { format!(" / {}", fmt_c4(v)) }
            }
        }
    };
    Some(format!("{canon}({s0} {s1} {s2}{alpha_part})"))
}

fn serialize_specified_relative(fn_name: &str, args: &[Token]) -> Option<String> {
    let comps = split_components(args);
    let canon_fn = match fn_name {
        "rgba" => "rgb",
        "hsla" => "hsl",
        other => other,
    };
    let origin = serialize_specified_one(*comps.get(1)?)?;
    let ser_chan = |tok: &[Token]| -> String {
        if let Some(id) = comp_ident(tok) {
            return id.to_ascii_lowercase();
        }
        match tok {
            [Token::Number { value, .. }] => fmt_c4(f64::from(*value)),
            [Token::Percentage(v)] => format!("{}%", fmt_c4(f64::from(*v))),
            [Token::Dimension { value, unit, .. }] => {
                if let Some(deg) = crate::calc::angle_degrees_f64(f64::from(*value), unit) {
                    format!("{}deg", fmt_c4(deg))
                } else {
                    crate::tokenizer::serialize(tok)
                }
            }
            _ => crate::calc_serialize::canonicalize_math_in_tokens_with_idents(tok)
                .unwrap_or_else(|| crate::tokenizer::serialize(tok)),
        }
    };
    if canon_fn == "alpha" {
        return match &comps[2..] {
            [slash, a] if matches!(*slash, [Token::Delim('/')]) => {
                Some(format!("alpha(from {origin} / {})", ser_chan(a)))
            }
            _ => None,
        };
    }
    let (space_prefix, rest) = if canon_fn == "color" {
        let mut sp = comp_ident(*comps.get(2)?)?.to_ascii_lowercase();
        if sp == "xyz" { sp = "xyz-d65".to_owned(); }
        (format!(" {sp}"), &comps[3..])
    } else {
        (String::new(), &comps[2..])
    };
    match rest {
        [c0, c1, c2] => Some(format!(
            "{canon_fn}(from {origin}{space_prefix} {} {} {})",
            ser_chan(c0), ser_chan(c1), ser_chan(c2)
        )),
        [c0, c1, c2, slash, al] if matches!(*slash, [Token::Delim('/')]) => Some(format!(
            "{canon_fn}(from {origin}{space_prefix} {} {} {} / {})",
            ser_chan(c0), ser_chan(c1), ser_chan(c2), ser_chan(al)
        )),
        _ => None,
    }
}

fn has_relative_calc_unit(tokens: &[Token]) -> bool {
    let mut i = 0;
    while i < tokens.len() {
        if let Token::Function(name) = &tokens[i] {
            // Values known only per element keep the function as written.
            if ["random", "sibling-index", "sibling-count"].iter().any(|f| name.eq_ignore_ascii_case(f)) {
                return true;
            }
            if crate::calc::is_math_function(name) {
                let end = block_end(tokens, i);
                if tokens[i + 1..end.min(tokens.len())].iter().any(|t| {
                    matches!(t, Token::Dimension { unit, .. } if !matches!(
                        unit.to_ascii_lowercase().as_str(),
                        "deg" | "rad" | "grad" | "turn"
                    ))
                }) {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}
