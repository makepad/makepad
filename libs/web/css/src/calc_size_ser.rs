#![forbid(unsafe_code)]
//! Serialization of the basis and calculation in a CSS Values 5 calc-size().
use crate::shorthand::trim;
use crate::tokenizer::{block_end, serialize, Token};
use super::{fmt_node, is_math_function, Parser, SpecNode};
use crate::calc_simplify::{simplify_product, simplify_sum};
use crate::values::{comp_function, comp_ident, split_commas};

/// Serialize a <calc-sum> without the outer calc() wrapper. The math
/// serializer retains authored relative units unless a computed context is supplied.
fn size_sum_css(tokens: &[Token], ctx: Option<&crate::values::LengthCtx>) -> Option<String> {
    let mut wrapped = Vec::with_capacity(tokens.len() + 2);
    wrapped.push(Token::Function("calc".into()));
    for token in tokens {
        let computed = match (token, ctx) {
            (Token::Dimension { value, unit, has_sign, .. }, Some(ctx)) => {
                crate::values::unit_to_px(*value, unit, ctx).map(|px| Token::Dimension {
                    value: px, unit: "px".into(), is_integer: px.fract() == 0.0, has_sign: *has_sign,
                })
            }
            _ => None,
        };
        wrapped.push(computed.unwrap_or_else(|| token.clone()));
    }
    wrapped.push(Token::RightParen);
    let s = canonicalize_math_in_tokens_with_idents(&wrapped)?;
    Some(s.strip_prefix("calc(").and_then(|v| v.strip_suffix(')')).unwrap_or(&s).to_owned())
}

/// `Σ weight · calculation` over calc-size() calculations (each may hold `size`),
/// simplified and serialized without a `calc()` wrapper. A weight that cancels
/// a coefficient leaves the bare term: `(4 * size) * 0.25` is `size`. A weight
/// of exactly 1 keeps its factor, as `size * 1` canonicalizes to `1 * size`.
pub(crate) fn weighted_size_sum(terms: &[(&[Token], f64)]) -> Option<String> {
    let mut nodes = Vec::with_capacity(terms.len());
    for (tokens, weight) in terms {
        let mut wrapped = Vec::with_capacity(tokens.len() + 2);
        wrapped.push(Token::Function("calc".into()));
        wrapped.extend_from_slice(tokens);
        wrapped.push(Token::RightParen);
        let mut p = Parser { t: &wrapped, pos: 0, depth: 0, allow_idents: true };
        let node = p.parse_value()?;
        p.skip_ws();
        if p.pos < wrapped.len() {
            return None;
        }
        nodes.push(match simplify_product(vec![node, SpecNode::Num(*weight)]) {
            SpecNode::Product(mut f) if *weight != 1.0 && f.len() == 2 && matches!(f[0], SpecNode::Num(c) if c == 1.0) => f.pop()?,
            other => other,
        });
    }
    let mut out = String::new();
    fmt_node(&simplify_sum(nodes), &mut out, false, false);
    Some(out)
}

/// The specified or computed serialization of a validated calc-size() value.
pub(crate) fn calc_size_css(tokens: &[Token], ctx: Option<&crate::values::LengthCtx>) -> Option<String> {
    let (name, args) = comp_function(trim(tokens))?;
    if !name.eq_ignore_ascii_case("calc-size") { return None; }
    let parts = split_commas(args);
    let (base, sum) = match parts.as_slice() {
        [base, sum] => (*base, *sum),
        [base] if crate::shorthand::ident_in(trim(base), &["auto"]) => return Some("calc-size(auto, size)".into()),
        _ => return None,
    };
    let base = trim(base);
    let basis = if let Some(kw) = comp_ident(base) {
        kw.to_ascii_lowercase()
    } else if let Some((name, args)) = comp_function(base).filter(|(n, _)| n.eq_ignore_ascii_case("fit-content")) {
        format!("{}({})", name.to_ascii_lowercase(), size_sum_css(args, ctx)?)
    } else if matches!(base.first(), Some(Token::Function(n)) if n.eq_ignore_ascii_case("calc-size")) {
        calc_size_css(base, ctx)?
    } else {
        size_sum_css(base, ctx)?
    };
    Some(format!("calc-size({basis}, {})", size_sum_css(sum, ctx)?))
}

/// Simplifies and serializes a single math function token slice (`calc(...)`, `min(...)`, ...).
pub(crate) fn serialize_math_fn(tokens: &[Token]) -> Option<String> {
    serialize_math_fn_opts(tokens, false)
}

fn serialize_math_fn_opts(tokens: &[Token], allow_idents: bool) -> Option<String> {
    if !matches!(tokens.first(), Some(Token::Function(n)) if is_math_function(n)) {
        return None;
    }
    let mut p = Parser { t: tokens, pos: 0, depth: 0, allow_idents };
    let node = p.parse_value()?;
    p.skip_ws();
    if p.pos < tokens.len() {
        return None;
    }
    let mut out = String::new();
    if node.is_math_fn_root() {
        fmt_node(&node, &mut out, false, false);
    } else {
        out.push_str("calc(");
        fmt_node(&node, &mut out, false, false);
        out.push(')');
    }
    Some(out)
}

/// Walks a declaration token stream and replaces every math function call with its canonical
/// CSS Values 4 specified-value serialization.
pub(crate) fn canonicalize_math_in_tokens(tokens: &[Token]) -> Option<String> {
    canonicalize_math_opts(tokens, false)
}

pub(crate) fn canonicalize_math_in_tokens_with_idents(tokens: &[Token]) -> Option<String> {
    canonicalize_math_opts(tokens, true)
}

fn canonicalize_math_opts(tokens: &[Token], allow_idents: bool) -> Option<String> {
    let has_math = tokens.iter().any(|t| matches!(t, Token::Function(n) if is_math_function(n)));
    if !has_math {
        return None;
    }
    let mut out = String::new();
    let mut i = 0;
    while i < tokens.len() {
        if let Token::Function(name) = &tokens[i] {
            let close = block_end(tokens, i);
            let next = (close + 1).min(tokens.len());
            if is_math_function(name) {
                if let Some(s) = serialize_math_fn_opts(&tokens[i..next], allow_idents) {
                    out.push_str(&s);
                    i = next;
                    continue;
                }
            } else {
                let inner_end = close.min(tokens.len());
                if let Some(inner) = canonicalize_math_opts(&tokens[i + 1..inner_end], allow_idents) {
                    out.push_str(&name.to_ascii_lowercase());
                    out.push('(');
                    out.push_str(&inner);
                    out.push(')');
                    i = next;
                    continue;
                }
            }
        }
        let start = i;
        i += 1;
        while i < tokens.len() && !matches!(tokens[i], Token::Function(_)) {
            i += 1;
        }
        out.push_str(&serialize(&tokens[start..i]));
    }
    Some(out)
}
