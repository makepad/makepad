//! Sample custom property tracks in their registered computed-value space.
use crate::anim_interp::{lerp, mix_color};
use makepad_web_css::{eval_timing, tokenize, AnimationSpec, ComputedStyle, Declaration, Multiplier,
    StyleEngine, Syntax, SyntaxType, TimingFunction, Token};
use makepad_web_types::Color;
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) struct CustomStop {
    pub offset: f32,
    pub value: Vec<Token>,
    pub timing: Option<TimingFunction>,
}
pub(crate) struct CustomTrack {
    pub name: String,
    pub stops: Vec<CustomStop>,
    syntax: Option<Syntax>,
}

fn resolve_custom_tokens(
    tokens: &[Token],
    lookup: &HashMap<String, Vec<Token>>,
    depth: u8,
) -> Option<Vec<Token>> {
    if depth > 16 { return None; }
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        if let Token::Function(name) = &tokens[i] {
            if name.eq_ignore_ascii_case("var") {
                let end = makepad_web_css::tokenizer::block_end(tokens, i);
                let inner = &tokens[i + 1..end.min(tokens.len())];
                let mut depth_p = 0u32;
                let mut comma = None;
                for (j, tok) in inner.iter().enumerate() {
                    if tok.is_open() { depth_p += 1; }
                    else if matches!(tok, Token::RightParen | Token::RightBracket | Token::RightBrace) { depth_p = depth_p.saturating_sub(1); }
                    else if depth_p == 0 && matches!(tok, Token::Comma) { comma = Some(j); break; }
                }
                let (var_part, fb_part) = match comma {
                    Some(c) => (&inner[..c], Some(&inner[c + 1..])),
                    None => (inner, None),
                };
                let var_name = var_part.iter().find_map(|t| match t {
                    Token::Ident(s) if s.starts_with("--") => Some(s.as_str()),
                    _ => None,
                })?;
                if let Some(val) = lookup.get(var_name) {
                    out.extend(resolve_custom_tokens(val, lookup, depth + 1)?);
                } else if let Some(fb) = fb_part {
                    out.extend(resolve_custom_tokens(fb, lookup, depth + 1)?);
                } else {
                    return None;
                }
                i = end + 1;
                continue;
            }
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    Some(out)
}

pub(crate) fn apply_kf_custom_props(
    base: &ComputedStyle,
    decls: &[Declaration],
) -> Option<(ComputedStyle, Vec<(String, Vec<Token>)>)> {
    let custom_decls: Vec<&Declaration> = decls.iter().filter(|d| !d.important && d.name.starts_with("--")).collect();
    if custom_decls.is_empty() { return None; }
    let mut kf_base = base.clone();
    let mut merged: HashMap<String, Vec<Token>> = base.custom_properties.iter().map(|(k, v)| (k.clone(), (**v).clone())).collect();
    for d in &custom_decls {
        merged.insert(d.name.clone(), d.value.clone());
    }
    let mut resolved = Vec::new();
    let kf_props = Arc::make_mut(&mut kf_base.custom_properties);
    for d in custom_decls {
        if let Some(val) = resolve_custom_tokens(&d.value, &merged, 0) {
            kf_props.insert(d.name.clone(), Arc::new(val.clone()));
            resolved.push((d.name.clone(), val));
        } else {
            kf_props.remove(&d.name);
        }
    }
    Some((kf_base, resolved))
}

pub(crate) fn push_custom_stops(
    custom_tracks: &mut Vec<CustomTrack>,
    offset: f32,
    resolved: Vec<(String, Vec<Token>)>,
    timing: Option<TimingFunction>,
    computed: &ComputedStyle,
    engine: &StyleEngine,
) {
    for (name, value) in resolved {
        let rule = engine.registry().get(&name);
        let value = if let Some(rule) = rule {
            if !makepad_web_css::matches_syntax(&rule.syntax, &value) { continue; }
            let Some(tokens) = computed.custom_properties.get(&name) else { continue };
            tokens.as_ref().clone()
        } else {
            value
        };
        let idx = custom_tracks.iter().position(|t| t.name == name).unwrap_or_else(|| {
            custom_tracks.push(CustomTrack { name, stops: vec![], syntax: rule.map(|r| r.syntax.clone()) });
            custom_tracks.len() - 1
        });
        custom_tracks[idx].stops.push(CustomStop { offset, value, timing });
    }
}

/// Endpoints have already gone through the cascade with the target's font and
/// viewport. Keep percentages symbolic until the consuming property has a basis.
fn interpolate_registered_custom(
    syntax: &Syntax, left: &[Token], right: &[Token], p: f32, current: Color,
) -> Option<Vec<Token>> {
    let Syntax::Typed(types) = syntax else { return None };
    for (ty, multiplier) in types {
        if *multiplier != Multiplier::One { continue; }
        let value = match (ty, left, right) {
            (SyntaxType::Number, [Token::Number { value: x, .. }], [Token::Number { value: y, .. }]) => {
                let value = lerp(*x, *y, p);
                vec![Token::Number { value, is_integer: value.fract() == 0., has_sign: value < 0. }]
            }
            (SyntaxType::Percentage | SyntaxType::LengthPercentage, [Token::Percentage(x)], [Token::Percentage(y)]) =>
                vec![Token::Percentage(lerp(*x, *y, p))],
            (SyntaxType::Length | SyntaxType::LengthPercentage | SyntaxType::Angle,
                [Token::Dimension { value: x, unit, .. }], [Token::Dimension { value: y, unit: other, .. }])
                if unit == other && ((unit == "deg" && *ty == SyntaxType::Angle)
                    || (unit == "px" && *ty != SyntaxType::Angle)) => {
                let value = lerp(*x, *y, p);
                vec![Token::Dimension { value, unit: unit.clone(), is_integer: value.fract() == 0., has_sign: value < 0. }]
            }
            (SyntaxType::Color, _, _) => {
                let (Some(a), Some(b)) = (makepad_web_css::parse_color(left, current),
                    makepad_web_css::parse_color(right, current)) else { continue };
                // Legacy colors interpolate in premultiplied sRGB. For modern
                // colors let the CSS color engine retain the Oklab coordinates.
                let modern = |tokens: &[Token]| matches!(tokens.first(), Some(Token::Function(f))
                    if matches!(f.as_str(), "color" | "lab" | "lch" | "oklab" | "oklch"));
                if (modern(left) || modern(right)) && (0.0..=1.0).contains(&p) {
                    use makepad_web_css::tokenizer::serialize;
                    return Some(tokenize(&format!("color-mix(in oklab, {}, {} {}%)",
                        serialize(left), serialize(right), 100. * p)));
                }
                let c = mix_color(a, b, p);
                tokenize(&format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, f32::from(c.a) / 255.))
            }
            (SyntaxType::LengthPercentage, _, _) => {
                let component = Syntax::Typed(vec![(SyntaxType::LengthPercentage, Multiplier::One)]);
                if !makepad_web_css::matches_syntax(&component, left)
                    || !makepad_web_css::matches_syntax(&component, right) { continue; }
                use makepad_web_css::tokenizer::serialize;
                tokenize(&format!("calc(({}) * {} + ({}) * {})", serialize(left), 1. - p, serialize(right), p))
            }
            _ => continue,
        };
        return Some(value);
    }
    None
}

pub(crate) fn sample_custom_tracks(
    spec: &AnimationSpec, custom_tracks: &[CustomTrack], value: f32,
    before_flag: bool, out: &mut ComputedStyle,
) -> Vec<(String, Vec<Token>)> {
    let mut changed = Vec::new();
    for track in custom_tracks {
        let idx = track.stops.partition_point(|stop| stop.offset <= value);
        let left = idx.checked_sub(1).map(|i| &track.stops[i]);
        let right = track.stops.get(idx);
        let low = left.map_or(0., |s| s.offset);
        let high = right.map_or(1., |s| s.offset);
        let timing = left.and_then(|s| s.timing).unwrap_or(spec.timing);
        let progress = if high == low {
            0.
        } else {
            eval_timing(timing, (value - low) / (high - low), before_flag)
        };
        let underlying = out.custom_properties.get(&track.name).map(Arc::as_ref);
        let a = left.map(|s| &s.value).or(underlying);
        let b = right.map(|s| &s.value).or(underlying);
        let interpolated = match (&track.syntax, a, b) {
            (Some(syntax), Some(a), Some(b)) if progress != 0. && progress != 1. =>
                interpolate_registered_custom(syntax, a, b, progress, out.inherited.color),
            _ => None,
        };
        if let Some(value) = interpolated.or_else(|| (if progress < 0.5 { a } else { b }).cloned()) {
            changed.push((track.name.clone(), value.clone()));
            Arc::make_mut(&mut out.custom_properties).insert(track.name.clone(), Arc::new(value));
        }
    }
    changed
}
