#![forbid(unsafe_code)]
//! `attr()` argument grammar (CSS Values 5 §7.7: name, namespace, `type()`
//! and unit syntax) and the `attr()`-taint tagging helpers, split from `attr.rs`.

use crate::calc::{parse_calc, parse_resolution, parse_time, CalcUnit, CalcVal};
use crate::registered::{matches_syntax, parse_syntax, Syntax, SyntaxType};
use crate::shorthand::trim;
use crate::tokenizer::{block_end, Token};
use crate::values::{
    comp_ident, valid_declaration_value, valid_free_form, valid_var_args, LengthCtx, RelativeUnit,
};
use std::collections::HashMap;
use std::sync::Arc;

/// Functions substituted at computed-value time. Custom functions keep the caller's spelling.
#[derive(Clone, Copy)]
pub(crate) enum Substitution {
    Var,
    Env,
    Attr,
    If,
    Inherit,
    Ident,
    RandomItem,
    Custom,
}

pub(crate) const SUBSTITUTIONS: &[(&str, Substitution)] = &[
    ("var", Substitution::Var),
    ("env", Substitution::Env),
    ("attr", Substitution::Attr),
    ("if", Substitution::If),
    ("inherit", Substitution::Inherit),
    ("ident", Substitution::Ident),
    ("random-item", Substitution::RandomItem),
];

impl Substitution {
    pub(crate) fn named(name: &str) -> Option<Self> {
        if name.starts_with("--") {
            return Some(Self::Custom);
        }
        SUBSTITUTIONS.iter().find(|(key, _)| name.eq_ignore_ascii_case(key)).map(|&(_, kind)| kind)
    }
}

/// True when `tokens` contains a function that requires computed-value substitution.
pub(crate) fn contains_subst(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Function(n) if Substitution::named(n).is_some()))
}

#[derive(Clone, Debug)]
pub(crate) enum AttrType {
    /// Legacy untyped `attr(name)`: missing attribute falls back to `""`.
    LegacyString,
    /// Explicit CSS Values 5 `attr(name raw-string)`: missing attribute fails without fallback.
    RawString,
    /// CSS Values 5 `attr(name number)`: strictly a single `<number-token>` (no `calc()`/`var()`).
    Number,
    Percent,
    Unit(String),
    Syntax(AttrSyntax),
}

#[derive(Clone, Debug)]
pub(crate) enum AttrSyntax {
    Universal,
    Ident,
    Frequency,
    Reg(Syntax),
    Union(Vec<AttrSyntax>),
}

const NON_RELATIVE_ATTR_UNITS: &[&str] = &[
    "px", "in", "cm", "mm", "q", "pt", "pc",
    "deg", "rad", "grad", "turn",
    "s", "ms", "hz", "khz",
    "dpi", "dpcm", "dppx", "x", "fr",
];

pub(crate) fn parse_attr_syntax_str(text: &str) -> Option<AttrSyntax> {
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if text.is_empty() {
        return None;
    }
    if text == "*" {
        return Some(AttrSyntax::Universal);
    }
    let parts: Vec<&str> = text.split('|').map(|s| s.trim_matches(|c: char| c.is_ascii_whitespace())).collect();
    if parts.len() > 1 {
        let mut out = Vec::with_capacity(parts.len());
        for p in parts {
            out.push(parse_attr_syntax_str(p)?);
        }
        return Some(AttrSyntax::Union(out));
    }
    let p = parts[0];
    // Forbid `<url>` in `attr(foo type(<url>))` per CSS Values 5 §4 security.
    if p == "<url>" || p == "<url>+" || p == "<url>#" {
        return None;
    }
    if p == "<ident>" {
        return Some(AttrSyntax::Ident);
    }
    if p == "<frequency>" {
        return Some(AttrSyntax::Frequency);
    }
    let syn = parse_syntax(p)?;
    if let Syntax::Typed(ref alts) = syn {
        if alts.iter().any(|(t, _)| *t == SyntaxType::Url) {
            return None;
        }
    }
    Some(AttrSyntax::Reg(syn))
}

pub(crate) fn matches_attr_syntax(syn: &AttrSyntax, tokens: &[Token]) -> bool {
    let v = trim(tokens);
    match syn {
        AttrSyntax::Universal => valid_declaration_value(v, false),
        AttrSyntax::Ident => comp_ident(v).is_some(),
        AttrSyntax::Frequency => matches!(v, [Token::Dimension { unit, .. }]
            if unit.eq_ignore_ascii_case("hz") || unit.eq_ignore_ascii_case("khz")),
        AttrSyntax::Union(alts) => alts.iter().any(|a| matches_attr_syntax(a, v)),
        AttrSyntax::Reg(s) => {
            if matches_syntax(s, v) {
                return true;
            }
            // Also accept calc() for <time>, <resolution>, <percentage>.
            let ctx = LengthCtx::default();
            if let Syntax::Typed(alts) = s {
                if let Some(one) = crate::values::only_component(v) {
                    return alts.iter().any(|(t, _)| match t {
                        SyntaxType::Time => parse_time(one, &ctx).is_some(),
                        SyntaxType::Resolution => parse_resolution(one, &ctx).is_some(),
                        SyntaxType::Percentage => matches!(parse_calc(one, &ctx), Some(CalcVal::Lin { unit: CalcUnit::Percent, .. })),
                        _ => false,
                    });
                }
            }
            false
        }
    }
}

/// Splits top-level `attr(...)` / `var(...)` args at the first comma, respecting nested blocks.
pub(crate) fn split_attr_args(args: &[Token], require_closed: bool) -> Option<(&[Token], Option<&[Token]>)> {
    let mut i = 0;
    while i < args.len() {
        match &args[i] {
            Token::Comma => return Some((&args[..i], Some(&args[i + 1..]))),
            Token::LeftParen | Token::LeftBracket | Token::LeftBrace | Token::Function(_) => {
                let end = block_end(args, i);
                if require_closed && end >= args.len() {
                    return None;
                }
                i = (end + 1).min(args.len());
            }
            Token::RightParen | Token::RightBracket | Token::RightBrace | Token::BadString | Token::BadUrl => {
                return None;
            }
            _ => i += 1,
        }
    }
    Some((args, None))
}

/// Validate even an unused fallback before resolving any dependencies.
pub(crate) fn checked_args(args: &[Token]) -> Option<(&[Token], Option<&[Token]>)> {
    let (head, fallback) = split_attr_args(args, false)?;
    if fallback.is_some_and(|fb| !valid_free_form(fb, true, false)) {
        return None;
    }
    Some((head, fallback.map(trim).map(crate::values::unwrap_braces)))
}

/// Parses `<attr-name> [<attr-type>]?` (the head before any `,`).
pub(crate) fn parse_attr_head(head: &[Token]) -> Option<(String, AttrType)> {
    let head = trim(head);
    if head.is_empty() {
        return None;
    }
    let mut i = 0;
    // Optional empty namespace prefix `|name` (HTML attributes have no namespace; `*|name` is invalid per Values 5).
    if matches!(head.get(i), Some(Token::Delim('|'))) {
        i += 1;
    }
    let Token::Ident(raw_name) = head.get(i)? else { return None };
    let attr_name = raw_name.to_string();
    i += 1;
    let rest = trim(&head[i..]);
    if rest.is_empty() {
        return Some((attr_name, AttrType::LegacyString));
    }
    let ty = match rest {
        [Token::Ident(w)] if w.eq_ignore_ascii_case("raw-string") => AttrType::RawString,
        [Token::Ident(w)] if w.eq_ignore_ascii_case("number") => AttrType::Number,
        [Token::Delim('%')] => AttrType::Percent,
        [Token::Ident(u)] => {
            let lu = u.to_ascii_lowercase();
            if NON_RELATIVE_ATTR_UNITS.contains(&lu.as_str()) || RelativeUnit::parse(&lu).is_some() {
                AttrType::Unit(lu)
            } else {
                return None;
            }
        }
        [Token::Function(fn_name), ..] if fn_name.eq_ignore_ascii_case("type") => {
            let end = block_end(rest, 0);
            if end < rest.len() && end + 1 != rest.len() {
                return None;
            }
            let inner = trim(&rest[1..end.min(rest.len())]);
            let syntax_str = crate::tokenizer::serialize(inner);
            AttrType::Syntax(parse_attr_syntax_str(&syntax_str)?)
        }
        _ => return None,
    };
    Some((attr_name, ty))
}

/// Validates substitution calls in a non-custom property at parse time.
pub(crate) fn valid_subst_calls(tokens: &[Token], require_closed: bool) -> bool {
    let valid_part = |part: &[Token], allow_empty| {
        valid_free_form(part, allow_empty, require_closed) && valid_subst_calls(part, require_closed)
    };
    let mut i = 0;
    while i < tokens.len() {
        let Token::Function(name) = &tokens[i] else {
            i += 1;
            continue;
        };
        let end = block_end(tokens, i);
        if require_closed && end >= tokens.len() {
            return false;
        }
        let args = &tokens[i + 1..end];
        use Substitution as S;
        let valid = match S::named(name) {
            Some(S::Var | S::Env | S::Inherit) => valid_var_args(args, require_closed),
            Some(S::Ident) => !trim(args).is_empty()
                && !crate::values::components(args).any(|c| c == [Token::Comma])
                && valid_part(args, false),
            Some(S::Attr) => {
                let Some((head, fallback)) = split_attr_args(args, require_closed) else { return false };
                valid_part(head, false) && fallback.is_none_or(|fb| valid_part(fb, true))
            }
            Some(S::If) => crate::if_fn::valid_if_args(args, require_closed),
            Some(S::RandomItem) => {
                let Some((key, items)) = crate::random_fn::split_item_args(args) else { return false };
                valid_part(key, false) && items.iter().all(|item| valid_part(item, true))
            }
            Some(S::Custom) => crate::function::valid_call_args(args, require_closed),
            None => valid_subst_calls(args, require_closed),
        };
        if !valid {
            return false;
        }
        i = end + 1;
    }
    true
}

pub(crate) type Tagged = (Token, bool);
pub(crate) type TaintMap = HashMap<String, Arc<Vec<bool>>>;

/// Consume the temporary tags, retaining whether the whole result needs taint.
pub(crate) fn untag(tokens: Vec<Tagged>) -> (Vec<Token>, bool) {
    let tainted = tokens.iter().any(|(_, t)| *t);
    (tokens.into_iter().map(|(t, _)| t).collect(), tainted)
}

pub(crate) fn tag_slice(tokens: &[Token], all: bool, taint: Option<&[bool]>) -> Vec<Tagged> {
    tokens.iter().enumerate().map(|(i, token)| {
        (token.clone(), all || taint.is_some_and(|v| v.get(i) == Some(&true)))
    }).collect()
}

/// Rejects any `attr()`-tainted token inside `url(...)`, `src(...)`, or a direct
/// `<string>` image source of `image-set(...)` (CSS Values 5 §4.2).
pub(crate) fn check_attr_taint(tokens: &[Tagged]) -> bool {
    fn walk(tokens: &[Tagged], in_url_fn: bool, in_image_set: bool) -> bool {
        let mut i = 0;
        while i < tokens.len() {
            let (tok, tainted) = &tokens[i];
            if in_url_fn && *tainted {
                return false;
            }
            match tok {
                Token::Url(_) if *tainted => return false,
                _ if in_image_set && *tainted => return false,
                Token::Function(name) => {
                    let close = crate::tokenizer::block_end_by(tokens, i, |(t, _)| t);
                    let inner = &tokens[i + 1..close.min(tokens.len())];
                    let is_url_fn = name.eq_ignore_ascii_case("url")
                        || name.eq_ignore_ascii_case("src")
                        || name.eq_ignore_ascii_case("image");
                    let is_img_set = name.eq_ignore_ascii_case("image-set") || name.eq_ignore_ascii_case("-webkit-image-set");
                    let is_gradient = name.to_ascii_lowercase().ends_with("-gradient");
                    // CSS Values 5 §4.2: any attr()-tainted token in `image-set()` (including
                    // resolutions and `type()`) makes it invalid, EXCEPT non-URL gradients inside it.
                    let child_img_set = if is_gradient { false } else { in_image_set || is_img_set };
                    if !walk(inner, in_url_fn || is_url_fn, child_img_set) {
                        return false;
                    }
                    i = (close + 1).min(tokens.len());
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        true
    }
    walk(tokens, false, false)
}
