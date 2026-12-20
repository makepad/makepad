//! CSS Color 4/5 specified-value canonical serialization for `CSSStyleDeclaration`
//! (`get_inline_property`), preserving `calc()` expressions, `color-mix()`,
//! relative color syntax (`from <color>`), `alpha()`, `contrast-color()`, and
//! `light-dark()`.
#![forbid(unsafe_code)]

use crate::calc::clean_f64;
use crate::color::{channel_tokens, color_function, is_system_color_name, Channel, ColorCtx};
use crate::color_rcs::{contains_currentcolor, fmt_c4, parse_parsed_color};
use crate::shorthand::trim;
use crate::tokenizer::{block_end, Token};
use crate::values::{comp_function, comp_ident, only_component, split_commas, split_components};
use makepad_web_types::Color;

/// Canonical CSS Color 4/5 specified-value serialization for `get_inline_property`.
pub(crate) fn serialize_specified_color(tokens: &[Token]) -> Option<String> {
    serialize_specified_one(only_component(trim(tokens))?)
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
            return serialize_mix("color-mix", args, None, &serialize_specified_one);
        }
        let name = color_function(&lname);
        let comps = split_components(args);
        if name == "alpha" || comps.first().is_some_and(|w| crate::shorthand::ident_in(w, &["from"])) {
            return serialize_specified_relative(name, &comps);
        }
        // Keep math in modern color functions and relative units in legacy colors.
        let preserve = match name {
            "lab" | "lch" | "oklab" | "oklch" | "color" => has_math_fn(args),
            "rgb" | "hsl" | "hwb" => has_relative_calc_unit(args),
            _ => false,
        };
        if preserve {
            return serialize_specified_calc(name, args, &comps);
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

fn profile_name(tok: &[Token]) -> Option<String> {
    let mut name = comp_ident(tok)?.to_ascii_lowercase();
    if name == "xyz" { name.push_str("-d65"); }
    Some(name)
}

fn serialize_specified_calc(name: &str, args: &[Token], comps: &[&[Token]]) -> Option<String> {
    let legacy = matches!(name, "rgb" | "hsl" | "hwb");
    let (prefix, rest) = if name == "color" {
        (format!("color({} ", profile_name(comps.first()?)?), &comps[1..])
    } else {
        (format!("{name}("), comps)
    };
    let mut parts = if legacy { split_commas(args) } else { Vec::new() };
    let ([c0, c1, c2], alpha_tok) = if parts.len() > 1 {
        if name == "hwb" { return None; }
        for part in &mut parts { *part = trim(part); }
        channel_tokens(&parts, true)?
    } else {
        channel_tokens(rest, false)?
    };
    let ser = |tok: &[Token], spec: Channel| -> Option<String> {
        if let Some(s) = crate::calc_serialize::serialize_math_fn(tok) {
            return Some(s);
        }
        if crate::shorthand::ident_in(tok, &["none"]) {
            return Some("none".to_owned());
        }
        let value = match tok {
            [Token::Number { value, .. }] => clean_f64(*value),
            [Token::Percentage(p)] => clean_f64(*p) * spec.percentage_base()? / 100.0,
            [Token::Dimension { value, unit, .. }] if matches!(spec, Channel::Hue) => {
                crate::calc::angle_degrees_f64(clean_f64(*value), unit)?
            }
            _ => return None,
        };
        Some(fmt_c4(match spec {
            Channel::Hue if legacy && !value.is_finite() => 0.0,
            Channel::Hue => value.rem_euclid(360.0),
            _ => spec.normalize(value),
        }))
    };
    let [x, y, z] = Channel::for_function(name)?;
    let (s0, s1, s2) = (ser(c0, x)?, ser(c1, y)?, ser(c2, z)?);
    let alpha_part = match alpha_tok {
        None => String::new(),
        Some(a) => {
            if let Some(s) = crate::calc_serialize::serialize_math_fn(a) {
                format!(" / {s}")
            } else if comp_ident(a).is_some_and(|w| w.eq_ignore_ascii_case("none")) {
                " / none".to_owned()
            } else {
                let v = match a {
                    [Token::Number { value, .. }] => clean_f64(*value).clamp(0.0, 1.0),
                    [Token::Percentage(p)] => (clean_f64(*p) / 100.0).clamp(0.0, 1.0),
                    _ => return None,
                };
                if (v - 1.0).abs() <= 1e-6 { String::new() } else { format!(" / {}", fmt_c4(v)) }
            }
        }
    };
    Some(format!("{prefix}{s0} {s1} {s2}{alpha_part})"))
}

/// `color-mix()` or `palette-mix()` arguments (CSS Color 5 §2.1, CSS Fonts 4 §9.2):
/// `<color-interpolation-method>?, [ <item> && <percentage [0,100]>? ]#`, each item written by
/// `item`. The default `in oklab` and a `shorter hue` are left out; omitted percentages are
/// filled in unless a `calc()` is present, and dropped again when all equal and summing to at
/// least 100%. A length context resolves each `calc()` percentage at computed-value time.
pub(crate) fn serialize_mix(name: &str, args: &[Token], ctx: Option<&crate::values::LengthCtx>, item: &dyn Fn(&[Token]) -> Option<String>) -> Option<String> {
    let pct_str = |tok: &[Token]| -> Option<(String, Option<f64>)> {
        match tok {
            [Token::Percentage(v)] if (0.0..=100.0).contains(v) => Some((format!("{}%", fmt_c4(f64::from(*v))), Some(f64::from(*v)))),
            [Token::Function(_), ..] if ctx.is_some() => {
                use crate::calc::{CalcUnit, CalcVal};
                let v = match crate::calc::parse_calc(tok, ctx?)? {
                    CalcVal::Lin { pct, unit: CalcUnit::Percent, .. } => pct,
                    CalcVal::Node(n, CalcUnit::Percent, _) => n.resolve(100.0),
                    _ => return None,
                };
                let v = f64::from(v).clamp(0.0, 100.0);
                Some((format!("{}%", fmt_c4(v)), Some(v)))
            }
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
    let (method, items) = crate::color_mix::mix_items(args, pct_str, |c, pct| Some((item(c)?, pct)))?;
    let weights = crate::calc::mix_weights(&items, |(_, pct)| *pct);
    let implicit = weights.as_ref().is_some_and(|(values, _)| {
        let first = values[0];
        let all_equal = values.iter().all(|v| (v - first).abs() < 1e-6);
        // Equal shares are implicit at 100% or above for color-mix(), but only
        // at exactly 100% for palette-mix().
        let total = first * items.len() as f64 - 100.0;
        all_equal && total > -1e-3 && (name == "color-mix" || total < 1e-3)
    });
    let interp = method.css("oklab");
    let mut out = format!("{name}({interp}");
    for (i, (color, pct)) in items.into_iter().enumerate() {
        if i > 0 || !interp.is_empty() { out.push_str(", "); }
        out.push_str(&color);
        if implicit { continue; }
        if let Some((css, _)) = pct {
            out.push(' ');
            out.push_str(&css);
        } else if let Some((values, _)) = &weights {
            out.push(' ');
            out.push_str(&fmt_c4(values[i]));
            out.push('%');
        }
    }
    out.push(')');
    Some(out)
}

fn serialize_specified_relative(name: &str, comps: &[&[Token]]) -> Option<String> {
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
    if name == "alpha" {
        return match &comps[2..] {
            [slash, a] if matches!(*slash, [Token::Delim('/')]) => {
                Some(format!("alpha(from {origin} / {})", ser_chan(a)))
            }
            _ => None,
        };
    }
    let (space_prefix, rest) = if name == "color" {
        (format!(" {}", profile_name(comps.get(2)?)?), &comps[3..])
    } else {
        (String::new(), &comps[2..])
    };
    let ([a, b, c], alpha) = channel_tokens(rest, false)?;
    let mut out = format!("{name}(from {origin}{space_prefix} {} {} {}", ser_chan(a), ser_chan(b), ser_chan(c));
    if let Some(alpha) = alpha {
        out.push_str(" / ");
        out.push_str(&ser_chan(alpha));
    }
    out.push(')');
    Some(out)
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
