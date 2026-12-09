#![forbid(unsafe_code)]
//! CSS Values 5 `inherit()` and `ident()` substitution functions, plus computed-value
//! normalization for `@property`-registered custom properties.

use crate::attr::{contains_subst, split_attr_args, untag, SubstCtx, Tagged};
use crate::calc::{parse_angle_ctx, parse_calc, parse_integer, parse_length, parse_length_percentage, parse_number, parse_resolution, parse_time, CalcUnit, CalcVal};
use crate::color::ColorCtx;
use crate::color_rcs::parse_parsed_color;
use crate::registered::{Multiplier, PropertyRule, Syntax, SyntaxType};
use crate::shorthand::trim;
use crate::tokenizer::{tokenize, Token};
use crate::values::{split_components, unwrap_braces, valid_free_form, LengthCtx, LengthPercentage};
use makepad_web_types::Color;
use std::sync::Arc;

/// Evaluates `inherit(--custom [, fallback]?)` (CSS Values 5 §3).
pub(crate) fn eval_inherit<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    args: &[Token],
    get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
    depth: usize,
) -> Option<Vec<Tagged>> {
    let (head, fallback) = split_attr_args(args, false)?;
    if let Some(fb) = fallback {
        if !valid_free_form(fb, true, false) {
            return None;
        }
    }
    let head = trim(head);
    let head_sub = if contains_subst(head) {
        Some(sctx.substitute(head, get_var, depth + 1)?)
    } else {
        None
    };
    let head_tainted = head_sub.as_ref().is_some_and(|v| v.iter().any(|(_, t)| *t));
    let head_tokens;
    let eff = if let Some(ref sub) = head_sub {
        head_tokens = untag(sub);
        unwrap_braces(&head_tokens)
    } else {
        unwrap_braces(head)
    };
    let var_name = match eff {
        [Token::Ident(s)] if s.starts_with("--") && s.len() > 2 => Some(s.as_str()),
        _ => None,
    };
    if let Some(name) = var_name {
        if let Some(env) = sctx.if_env {
            let parent_tainted = env.parent_taint.iter().any(|k| k == name);
            if let Some(parent_val) = env.parent_custom.get(name).cloned() {
                let tainted = head_tainted || parent_tainted;
                return Some(parent_val.iter().map(|t| (t.clone(), tainted)).collect());
            }
            if let Some(init) = env.registry.get(name).and_then(|r| r.initial.as_ref()) {
                return Some(init.iter().map(|t| (t.clone(), head_tainted)).collect());
            }
        }
    }
    let fb = fallback?;
    let mut out = sctx.substitute(unwrap_braces(trim(fb)), get_var, depth + 1)?;
    if head_tainted {
        for (_, t) in &mut out {
            *t = true;
        }
    }
    Some(out)
}

/// Evaluates `ident(<ident-arg>+)` (CSS Values 5 §5.1) into a single `Token::Ident`.
pub(crate) fn eval_ident<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    args: &[Token],
    get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
    depth: usize,
) -> Option<Vec<Tagged>> {
    let mut args = args.to_vec();
    crate::random_fn::canonicalize_early(&mut args);
    let sub = if contains_subst(&args) {
        sctx.substitute(&args, get_var, depth + 1)?
    } else {
        args.iter().map(|t| (t.clone(), false)).collect()
    };
    let any_tainted = sub.iter().any(|(_, t)| *t);
    let toks = untag(&sub);
    let comps = split_components(trim(&toks));
    if comps.is_empty() {
        return None;
    }
    let ctx = sctx.if_env.map(|e| e.length_ctx).unwrap_or_default();
    let mut joined = String::new();
    for c in comps {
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

/// True when `tokens` contains any font-relative length unit (`em`, `ex`, `cap`, `ch`, `ic`, `lh`).
pub(crate) fn has_font_relative_unit(tokens: &[Token]) -> bool {
    const UNITS: [&str; 6] = ["em", "ex", "cap", "ch", "ic", "lh"];
    tokens.iter().any(|t| matches!(t, Token::Dimension { unit, .. } if UNITS.iter().any(|u| unit.eq_ignore_ascii_case(u))))
}

/// Computes canonical tokens for a `@property`-registered custom property value
/// (resolving `<color>` to `rgb(...)`/CSS Color 4 and `<length>` to `px`).
pub(crate) fn compute_registered_tokens(
    rule: &PropertyRule,
    tokens: &[Token],
    ctx: &LengthCtx,
    dark_mode: bool,
) -> Vec<Token> {
    let Syntax::Typed(alts) = &rule.syntax else {
        return tokens.to_vec();
    };
    let comps = split_components(trim(tokens));
    if comps.len() != 1 {
        return tokens.to_vec();
    }
    let one = comps[0];
    for (ty, mult) in alts {
        if *mult != Multiplier::One {
            continue;
        }
        match ty {
            SyntaxType::Color => {
                let cc = ColorCtx { current: Color::BLACK, dark_mode };
                if let Some(pc) = parse_parsed_color(one, cc) {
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
                    let v = if dppx == 0.0 { 0.0 } else { dppx };
                    return vec![Token::Dimension {
                        value: v,
                        unit: "dppx".to_owned(),
                        is_integer: v.fract() == 0.0,
                        has_sign: v < 0.0,
                    }];
                }
            }
            SyntaxType::Percentage => {
                let pct = match one {
                    [Token::Percentage(p)] => Some(*p),
                    [Token::Function(_), ..] => match parse_calc(one, ctx) {
                        Some(CalcVal::Lin { unit: CalcUnit::Percent, pct, .. }) => Some(pct),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(p) = pct {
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
    }
    tokens.to_vec()
}
