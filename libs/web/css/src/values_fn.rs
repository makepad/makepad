#![forbid(unsafe_code)]
//! CSS Values 5 `inherit()` and `ident()` substitution functions, plus computed-value
//! normalization for `@property`-registered custom properties.

use crate::attr::{checked_args, tag_slice, Lookup, SubstCtx, Tagged};
use crate::calc::{parse_angle_ctx, parse_calc, parse_integer, parse_length, parse_length_percentage, parse_number, parse_resolution, parse_time, CalcUnit, CalcVal};
use crate::color::ColorCtx;
use crate::color_rcs::parse_parsed_color;
use crate::registered::{Multiplier, PropertyRule, Syntax, SyntaxType};
use crate::shorthand::trim;
use crate::tokenizer::{tokenize, Token};
use crate::values::{components, dashed_ident, split_components, unwrap_braces, LengthCtx, LengthPercentage};

/// Evaluates `inherit(--custom [, fallback]?)` (CSS Values 5 §3).
pub(crate) fn eval_inherit<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    args: &[Token],
    get_var: &mut Lookup<'_>,
    depth: usize,
) -> Option<Vec<Tagged>> {
    let (head, fallback) = checked_args(args)?;
    let (head, tainted) = sctx.resolve_input(trim(head), get_var, depth)?;
    if let Some(name) = dashed_ident(unwrap_braces(&head)) {
        // Inside a custom function the parent is the caller's frame.
        if let Some(caller) = crate::function::caller_value(name) {
            if let Some((value, taint)) = caller {
                return Some(tag_slice(&value, tainted, taint.as_deref().map(Vec::as_slice)));
            }
        } else if let Some(env) = sctx.if_env {
            if let Some(value) = env.parent_custom.get(name) {
                let inherited = env.parent_taint.iter().any(|k| k == name);
                return Some(tag_slice(value, tainted || inherited, None));
            }
            if let Some(init) = env.registry.get(name).and_then(|r| r.initial.as_ref()) {
                return Some(tag_slice(init, tainted, None));
            }
        }
    }
    sctx.substitute_tainted(fallback?, get_var, depth, tainted)
}

/// Evaluates `ident(<ident-arg>+)` (CSS Values 5 §5.1) into a single `Token::Ident`.
pub(crate) fn eval_ident<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    args: &[Token],
    get_var: &mut Lookup<'_>,
    depth: usize,
) -> Option<Vec<Tagged>> {
    let args = crate::random_fn::named_early(args);
    let (toks, any_tainted) = sctx.resolve_input(&args, get_var, depth)?;
    let ctx = sctx.if_env.map(|e| e.length_ctx).unwrap_or_default();
    let mut joined = String::new();
    for c in components(trim(&toks)) {
        match c {
            [Token::String(s)] | [Token::Ident(s)] => joined.push_str(s),
            [Token::Number { value, is_integer: true, .. }] => {
                joined.push_str(&format!("{}", *value as i64));
            }
            [Token::Function(_), ..] => {
                let n = parse_integer(c, &ctx)?;
                joined.push_str(&n.to_string());
            }
            _ => return None,
        }
    }
    if joined.is_empty() {
        return None;
    }
    Some(vec![(Token::Ident(joined), any_tainted)])
}

/// Computes canonical tokens for a `@property`-registered custom property value
/// (resolving `<color>` to `rgb(...)`/CSS Color 4 and `<length>` to `px`).
pub(crate) fn compute_registered_tokens(
    rule: &PropertyRule,
    tokens: &[Token],
    ctx: &LengthCtx,
    color: ColorCtx,
) -> Vec<Token> {
    let Syntax::Typed(alts) = &rule.syntax else {
        return tokens.to_vec();
    };
    let Some((ty, mult)) = crate::registered::matching_type(alts, tokens) else { return tokens.to_vec() };
    if *mult == Multiplier::One {
        return compute_item(ty, trim(tokens), ctx, color);
    }
    let items = match mult {
        Multiplier::Comma => crate::values::split_commas(trim(tokens)),
        _ => split_components(trim(tokens)),
    };
    let mut out = Vec::new();
    for (i, part) in items.into_iter().enumerate() {
        if i > 0 {
            if *mult == Multiplier::Comma {
                out.push(Token::Comma);
            }
            out.push(Token::Whitespace);
        }
        out.extend(compute_item(ty, trim(part), ctx, color));
    }
    out
}

fn compute_item(ty: &SyntaxType, one: &[Token], ctx: &LengthCtx, color: ColorCtx) -> Vec<Token> {
    match ty {
        SyntaxType::Url | SyntaxType::Image => {
            if let [Token::Url(url)] = one {
                return vec![Token::Function("url".into()), Token::String(url.clone()), Token::RightParen];
            }
        }
        SyntaxType::TransformFunction | SyntaxType::TransformList => {
            if let Some(value) = crate::cssom_specified::ser_transform_list(one, Some(ctx))
                .or_else(|| crate::anim::anim_transform::registered_mix(one, ctx))
            {
                return tokenize(&value);
            }
        }
        SyntaxType::Color => {
            if let Some(pc) = parse_parsed_color(one, color) {
                return tokenize(&pc.serialize_computed());
            }
        }
        SyntaxType::Length => {
            if let Some(px) = parse_length(one, ctx) {
                let v = if px == 0.0 { 0.0 } else { px };
                return vec![Token::Dimension {
                    value: v,
                    unit: "px".to_owned(),
                    is_integer: v.fract() == 0.0,
                    has_sign: v < 0.0,
                }];
            }
        }
        SyntaxType::Number => {
            if let Some(n) = parse_number(one, ctx) {
                let v = if n == 0.0 { 0.0 } else { n };
                return vec![Token::Number {
                    value: v,
                    is_integer: v.fract() == 0.0,
                    has_sign: v < 0.0,
                }];
            }
        }
        SyntaxType::Integer => {
            if let [Token::Integer { value, overflow, .. }] = one {
                return vec![Token::Integer { value: *value, has_sign: *value < 0, overflow: overflow.clone() }];
            }
            if let Some(n) = parse_integer(one, ctx) {
                return vec![Token::Number {
                    value: n as f32,
                    is_integer: true,
                    has_sign: n < 0,
                }];
            }
        }
        SyntaxType::Angle => {
            if !matches!(one, [Token::Number { .. }]) {
                if let Some(deg) = parse_angle_ctx(one, ctx) {
                    let v = if deg == 0.0 { 0.0 } else { deg };
                    return vec![Token::Dimension {
                        value: v,
                        unit: "deg".to_owned(),
                        is_integer: v.fract() == 0.0,
                        has_sign: v < 0.0,
                    }];
                }
            }
        }
        SyntaxType::Time => {
            if let Some(sec) = parse_time(one, ctx) {
                let v = if sec == 0.0 { 0.0 } else { sec };
                return vec![Token::Dimension {
                    value: v,
                    unit: "s".to_owned(),
                    is_integer: v.fract() == 0.0,
                    has_sign: v < 0.0,
                }];
            }
        }
        SyntaxType::Resolution => {
            if let Some(dppx) = parse_resolution(one, ctx) {
                let v = dppx.max(0.0);
                return vec![Token::Dimension {
                    value: v,
                    unit: "dppx".to_owned(),
                    is_integer: v.fract() == 0.0,
                    has_sign: v < 0.0,
                }];
            }
        }
        SyntaxType::Percentage => {
            if let Some(p) = crate::calc::parse_percentage(one, ctx) {
                return vec![Token::Percentage(if p == 0.0 { 0.0 } else { p })];
            }
        }
        SyntaxType::LengthPercentage => {
            // A mixed calculation keeps its percentage dependency even when
            // the percentage coefficient is zero (CSS Values 4 §10.12).
            if let Some(CalcVal::Lin { unit: CalcUnit::LengthPercent, val, pct, .. }) = parse_calc(one, ctx) {
                if pct == 0.0 {
                    let sign = if val < 0.0 { "-" } else { "+" };
                    return tokenize(&format!("calc(0% {sign} {})", crate::cssom_serialize::px(val.abs())));
                }
            }
            if let Some(lp) = parse_length_percentage(one, ctx) {
                let s = match lp {
                    LengthPercentage::Px(v) => format!("{}px", if v == 0.0 { 0.0 } else { v }),
                    LengthPercentage::Percent(p) => format!("{}%", if p == 0.0 { 0.0 } else { p }),
                    LengthPercentage::Calc(n) => crate::cssom_serialize::format_calc_lp(&n),
                };
                return tokenize(&s);
            }
        }
        _ => {}
    }
    one.to_vec()
}
