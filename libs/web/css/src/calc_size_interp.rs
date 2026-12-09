#![forbid(unsafe_code)]
//! CSS Values 5 §8.1.1 interpolation of `calc-size()` values. Both endpoints
//! are read before a common basis is chosen: a plain length takes the other
//! endpoint's nested basis as it stands, and two explicit calculations expand
//! their nested bases by substituting each inner calculation, grouped, for
//! `size` in the outer one (beneath `min()`, `max()`, sums and products too).

use crate::prop_id::PropId;
use crate::shorthand::trim;
use crate::style::ComputedStyle;
use crate::tokenizer::{serialize, tokenize, Token};
use crate::values::{comp_function, parse_length_percentage, split_commas};

/// One endpoint as a basis and the calculation over it.
struct Endpoint {
    basis: String,
    expr: Vec<Token>,
    /// A sizing keyword outside `calc-size()`, whose calculation is `size`.
    keyword: bool,
    /// A `<length-percentage>` outside `calc-size()`.
    plain: bool,
    /// The nested `calc-size()` basis and the outer calculation, unexpanded.
    nested: Option<(String, Vec<Token>)>,
}

fn is_size(t: &Token) -> bool {
    matches!(t, Token::Ident(s) if s.eq_ignore_ascii_case("size"))
}

fn calc_size_args(tokens: &[Token]) -> Option<(&[Token], &[Token])> {
    let (name, args) = comp_function(trim(tokens))?;
    if !name.eq_ignore_ascii_case("calc-size") {
        return None;
    }
    match split_commas(args).as_slice() {
        [basis, sum] => Some((trim(basis), trim(sum))),
        _ => None,
    }
}

/// `expr` with each `size` replaced by the grouped `inner`. The expanded length
/// is counted before anything is materialized; past the substitution limit the
/// pair falls back to discrete interpolation.
fn substitute(expr: &[Token], inner: &[Token]) -> Option<Vec<Token>> {
    let refs = expr.iter().filter(|t| is_size(t)).count();
    let len = refs.checked_mul(inner.len() + 1)?.checked_add(expr.len())?;
    if len > crate::values::MAX_SUBSTITUTED_TOKENS {
        return None;
    }
    let mut out = Vec::with_capacity(len);
    for t in expr {
        if is_size(t) {
            out.push(Token::LeftParen);
            out.extend_from_slice(inner);
            out.push(Token::RightParen);
        } else {
            out.push(t.clone());
        }
    }
    Some(out)
}

/// Whether a non-keyword basis is a `<calc-sum>`: `50% + 10px`, `calc(...)`, `min(...)`.
fn is_calc_sum(basis: &[Token]) -> bool {
    let ctx = Default::default();
    if parse_length_percentage(basis, &ctx).is_some() {
        return true;
    }
    let mut wrapped = Vec::with_capacity(basis.len() + 2);
    wrapped.push(Token::Function("calc".into()));
    wrapped.extend_from_slice(basis);
    wrapped.push(Token::RightParen);
    parse_length_percentage(&wrapped, &ctx).is_some()
}

/// `basis` with each percentage `p%` replaced by `(p / 100 * size)`, beneath
/// `min()`, `max()` and sums alike.
fn scale_percentages(basis: &[Token]) -> Vec<Token> {
    let mut out = Vec::with_capacity(basis.len());
    for t in basis {
        match t {
            Token::Percentage(n) => {
                out.push(Token::LeftParen);
                out.extend(tokenize(&format!("{} * size", n / 100.0)));
                out.push(Token::RightParen);
            }
            t => out.push(t.clone()),
        }
    }
    out
}

/// The innermost basis and the fully expanded calculation. A `<calc-sum>`
/// basis without a percentage folds into `any`; one with a percentage, even
/// `0%` or one inside `min()`, becomes `100%` with each percentage scaled
/// against `size`, so it still resolves against an indefinite size as a basis would.
fn expand(basis: &[Token], sum: &[Token]) -> Option<(String, Vec<Token>)> {
    if let Some((inner_basis, inner_sum)) = calc_size_args(basis) {
        let (basis, inner) = expand(inner_basis, inner_sum)?;
        return Some((basis, substitute(sum, &inner)?));
    }
    match basis {
        [Token::Percentage(n)] => {
            let scaled = tokenize(&format!("{} * size", n / 100.0));
            Some(("100%".to_owned(), substitute(sum, &scaled)?))
        }
        [Token::Dimension { .. }] => Some(("any".to_owned(), substitute(sum, basis)?)),
        _ if is_calc_sum(basis) => match basis.iter().any(|t| matches!(t, Token::Percentage(_))) {
            true => Some(("100%".to_owned(), substitute(sum, &scale_percentages(basis))?)),
            false => Some(("any".to_owned(), substitute(sum, basis)?)),
        },
        _ => Some((serialize(basis).trim().to_owned(), sum.to_vec())),
    }
}

fn endpoint(style: &ComputedStyle, id: PropId) -> Option<Endpoint> {
    let css = crate::serialize_computed_property(style, None, None, Default::default(), id.name());
    let tokens = tokenize(&css);
    if let Some((basis, sum)) = calc_size_args(&tokens) {
        let nested = calc_size_args(basis).map(|_| (serialize(basis).trim().to_owned(), sum.to_vec()));
        let (basis, expr) = expand(basis, sum)?;
        return Some(Endpoint { basis, expr, keyword: false, plain: false, nested });
    }
    let keyword = |basis: String| Endpoint { basis, expr: tokenize("size"), keyword: true, plain: false, nested: None };
    match css.as_str() {
        "none" | "normal" => None,
        "auto" | "content" | "fit-content" | "min-content" | "max-content" | "stretch" | "-webkit-fill-available" => {
            Some(keyword(css))
        }
        _ if css.starts_with("fit-content(") => Some(keyword(css)),
        _ => {
            parse_length_percentage(&tokens, &Default::default())?;
            Some(Endpoint { basis: "any".to_owned(), expr: tokens, keyword: false, plain: true, nested: None })
        }
    }
}

/// The `calc-size()` text at progress `p` from `a` to `b`, or `None` when the
/// pair interpolates discretely (no common basis, or keywords not allowed).
pub(super) fn interpolate(a: &ComputedStyle, b: &ComputedStyle, id: PropId, allow_keywords: bool, p: f32) -> Option<String> {
    let (mut x, mut y) = (endpoint(a, id)?, endpoint(b, id)?);
    let explicit = |s: &ComputedStyle| s.box_style.ext.as_ref().and_then(|e| e.extra(id)).is_some();
    if x.keyword && y.keyword || !allow_keywords && (x.keyword || y.keyword) && !(explicit(a) || explicit(b)) {
        return None;
    }
    // A plain length interpolates into the other endpoint's nested basis unchanged.
    let (x_plain, y_plain) = (x.plain, y.plain);
    for (plain, other) in [(x_plain, &mut y), (y_plain, &mut x)] {
        if let Some((basis, expr)) = other.nested.take().filter(|_| plain) {
            (other.basis, other.expr) = (basis, expr);
        }
    }
    let basis = if x.basis == "any" {
        y.basis
    } else if y.basis == "any" || x.basis == y.basis {
        x.basis
    } else {
        return None;
    };
    let p = f64::from(p);
    let sum = crate::calc_serialize::weighted_size_sum(&[(&x.expr, 1.0 - p), (&y.expr, p)])?;
    Some(format!("calc-size({basis}, {sum})"))
}
