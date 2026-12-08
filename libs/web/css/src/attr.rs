//! CSS Values 5 `attr()` and unified `var()`/`attr()` substitution with joint
//! cycle detection, `@property` syntax checks, and `attr()`-taint URL security.

use crate::calc::{parse_calc, parse_resolution, parse_time, CalcUnit, CalcVal};
use crate::registered::{matches_syntax, parse_syntax, Registry, Syntax, SyntaxType};
use crate::scoping::{RevertKind, Stage};
use crate::shorthand::{trim, Prepared};
use crate::style::CustomProperties;
use crate::tokenizer::{block_end, tokenize, Token};
use crate::values::{
    comp_ident, split_components, unwrap_braces, valid_declaration_value, valid_free_form,
    valid_var_args, LengthCtx,
};
use std::collections::HashMap;
use std::sync::Arc;

const MAX_DEPTH: usize = 32;
const MAX_TOKENS: usize = 65_536;

/// True when `tokens` contains a `var(...)`, `env(...)`, `attr(...)`, `if(...)`,
/// `inherit(...)`, or `ident(...)` function that requires computed-value substitution.
pub(crate) fn contains_subst(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| {
        matches!(t, Token::Function(n) if n.eq_ignore_ascii_case("var")
            || n.eq_ignore_ascii_case("env")
            || n.eq_ignore_ascii_case("attr")
            || n.eq_ignore_ascii_case("if")
            || n.eq_ignore_ascii_case("inherit")
            || n.eq_ignore_ascii_case("ident"))
    })
}

#[derive(Clone, Debug)]
enum AttrType {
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
enum AttrSyntax {
    Universal,
    Ident,
    Frequency,
    Reg(Syntax),
    Union(Vec<AttrSyntax>),
}

const VALID_UNITS: &[&str] = &[
    "px", "in", "cm", "mm", "q", "pt", "pc",
    "em", "ex", "cap", "ch", "ic", "rem", "rex", "rcap", "rch", "ric", "lh", "rlh",
    "vw", "vh", "vi", "vb", "vmin", "vmax",
    "svw", "svh", "svi", "svb", "svmin", "svmax",
    "lvw", "lvh", "lvi", "lvb", "lvmin", "lvmax",
    "dvw", "dvh", "dvi", "dvb", "dvmin", "dvmax",
    "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax",
    "deg", "rad", "grad", "turn",
    "s", "ms", "hz", "khz",
    "dpi", "dpcm", "dppx", "x", "fr",
];

fn parse_attr_syntax_str(text: &str) -> Option<AttrSyntax> {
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

fn matches_attr_syntax(syn: &AttrSyntax, tokens: &[Token]) -> bool {
    let v = trim(tokens);
    match syn {
        AttrSyntax::Universal => valid_declaration_value(v, false),
        AttrSyntax::Ident => matches!(split_components(v).as_slice(), [one] if comp_ident(one).is_some()),
        AttrSyntax::Frequency => matches!(split_components(v).as_slice(),
            [[Token::Dimension { unit, .. }]] if unit.eq_ignore_ascii_case("hz") || unit.eq_ignore_ascii_case("khz")),
        AttrSyntax::Union(alts) => alts.iter().any(|a| matches_attr_syntax(a, v)),
        AttrSyntax::Reg(s) => {
            if matches_syntax(s, v) {
                return true;
            }
            // Also accept calc() for <time>, <resolution>, <percentage>.
            let ctx = LengthCtx::default();
            if let Syntax::Typed(alts) = s {
                if let [one] = split_components(v).as_slice() {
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

/// Parses `<attr-name> [<attr-type>]?` (the head before any `,`).
fn parse_attr_head(head: &[Token]) -> Option<(String, AttrType)> {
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
    let attr_name = raw_name.to_ascii_lowercase();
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
            if VALID_UNITS.contains(&lu.as_str()) {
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

/// Validates all `var(...)` and `attr(...)` calls in a non-custom property at parse time.
pub(crate) fn valid_subst_calls(tokens: &[Token], require_closed: bool) -> bool {
    let mut i = 0;
    while i < tokens.len() {
        if let Token::Function(name) = &tokens[i] {
            let end = block_end(tokens, i);
            if require_closed && end >= tokens.len() {
                return false;
            }
            let args = &tokens[i + 1..end.min(tokens.len())];
            if name.eq_ignore_ascii_case("var") || name.eq_ignore_ascii_case("inherit") {
                if !valid_var_args(args, require_closed) {
                    return false;
                }
            } else if name.eq_ignore_ascii_case("ident") {
                if trim(args).is_empty() || crate::values::components(args).any(|c| c == [Token::Comma])
                    || !valid_free_form(args, false, require_closed) || !valid_subst_calls(args, require_closed) {
                    return false;
                }
            } else if name.eq_ignore_ascii_case("attr") {
                let Some((head, fb)) = split_attr_args(args, require_closed) else { return false };
                if !valid_free_form(head, false, require_closed) {
                    return false;
                }
                if let Some(fb) = fb {
                    if !valid_free_form(fb, true, require_closed) {
                        return false;
                    }
                    if !valid_subst_calls(fb, require_closed) {
                        return false;
                    }
                }
                if !valid_subst_calls(head, require_closed) {
                    return false;
                }
            } else if name.eq_ignore_ascii_case("if") {
                if !crate::if_fn::valid_if_args(args, require_closed) {
                    return false;
                }
            } else if !valid_subst_calls(args, require_closed) {
                return false;
            }
            i = (end + 1).min(tokens.len());
            continue;
        }
        i += 1;
    }
    true
}

pub(crate) type Tagged = (Token, bool);
pub(crate) type TaintMap = HashMap<String, Arc<Vec<bool>>>;

pub(crate) fn untag(v: &[Tagged]) -> Vec<Token> {
    v.iter().map(|(t, _)| t.clone()).collect()
}

fn tag_slice(toks: &[Token], taint: Option<&[bool]>) -> Vec<Tagged> {
    toks.iter()
        .enumerate()
        .map(|(i, t)| (t.clone(), taint.and_then(|v| v.get(i).copied()).unwrap_or(false)))
        .collect()
}

/// Rejects any `attr()`-tainted token inside `url(...)`, `src(...)`, or a direct
/// `<string>` image source of `image-set(...)` (CSS Values 5 §4.2).
fn check_attr_taint(tokens: &[Tagged]) -> bool {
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
                    let close = block_end_tagged(tokens, i);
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

fn block_end_tagged(tokens: &[Tagged], open: usize) -> usize {
    let raw: Vec<Token> = tokens.iter().map(|(t, _)| t.clone()).collect();
    block_end(&raw, open)
}

/// Substitution context shared across custom properties and regular properties.
pub(crate) struct SubstCtx<'a, F: Fn(&str) -> Option<String>> {
    attr: &'a F,
    // Each active attribute value is marked if it participates in a cycle.
    attr_stack: Vec<(String, bool)>,
    pub(crate) if_env: Option<crate::if_fn::IfEnv<'a>>,
}

impl<'a, F: Fn(&str) -> Option<String>> SubstCtx<'a, F> {
    pub(crate) fn substitute(
        &mut self,
        tokens: &[Token],
        get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
        depth: usize,
    ) -> Option<Vec<Tagged>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut out: Vec<Tagged> = Vec::with_capacity(tokens.len());
        let mut i = 0;
        let mut failed = false;
        while i < tokens.len() {
            if let Token::Function(name) = &tokens[i] {
                if name.eq_ignore_ascii_case("var") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    let sub = self.eval_var(args, get_var, depth, failed);
                    match sub {
                        Some(v) => {
                            if !failed {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                        }
                        None => failed = true,
                    }
                    continue;
                }
                if name.eq_ignore_ascii_case("env") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    if !failed {
                        match self.eval_env(args, get_var, depth) {
                            Some(v) => {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                            None => failed = true,
                        }
                    }
                    continue;
                }
                if name.eq_ignore_ascii_case("attr") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    if !failed {
                        match self.eval_attr(args, get_var, depth) {
                            Some(v) => {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                            None => failed = true,
                        }
                    }
                    continue;
                }
                if name.eq_ignore_ascii_case("if") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    if !failed {
                        match crate::if_fn::eval_if(self, args, get_var, depth) {
                            Some(v) => {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                            None => failed = true,
                        }
                    }
                    continue;
                }
                if name.eq_ignore_ascii_case("inherit") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    if !failed {
                        match crate::values_fn::eval_inherit(self, args, get_var, depth) {
                            Some(v) => {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                            None => failed = true,
                        }
                    }
                    continue;
                }
                if name.eq_ignore_ascii_case("ident") {
                    let end = block_end(tokens, i);
                    let args = &tokens[i + 1..end.min(tokens.len())];
                    i = (end + 1).min(tokens.len());
                    if !failed {
                        match crate::values_fn::eval_ident(self, args, get_var, depth) {
                            Some(v) => {
                                if out.len() + v.len() > MAX_TOKENS { return None; }
                                out.extend(v);
                            }
                            None => failed = true,
                        }
                    }
                    continue;
                }
            }
            if !failed {
                out.push((tokens[i].clone(), false));
            }
            i += 1;
        }
        (!failed).then_some(out)
    }

    fn eval_var(
        &mut self,
        args: &[Token],
        get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
        depth: usize,
        skip_fallback: bool,
    ) -> Option<Vec<Tagged>> {
        let (head, fallback) = split_attr_args(args, false)?;
        if let Some(fb) = fallback {
            if !valid_free_form(fb, true, false) {
                return None;
            }
        }
        let head = trim(head);
        let head_sub = if contains_subst(head) {
            self.substitute(head, get_var, depth + 1)
        } else {
            Some(head.iter().map(|t| (t.clone(), false)).collect())
        };
        let head_tainted = head_sub.as_ref().is_some_and(|v| v.iter().any(|(_, t)| *t));
        let valid_name_owned = head_sub.as_ref().and_then(|sub| {
            let untagged = untag(sub);
            match trim(unwrap_braces(&untagged)) {
                [Token::Ident(s)] if s.starts_with("--") && s.len() > 2 => Some(s.clone()),
                _ => None,
            }
        });
        if let Some(var_name) = valid_name_owned.as_deref() {
            if let Some((val, taint)) = get_var(var_name) {
                if skip_fallback {
                    return None;
                }
                if !contains_subst(&val) {
                    let mut res = tag_slice(&val, taint.as_deref().map(Vec::as_slice));
                    if head_tainted {
                        for (_, t) in &mut res { *t = true; }
                    }
                    return Some(res);
                }
                let mut sub = self.substitute(&val, get_var, depth + 1)?;
                if head_tainted || taint.as_deref().is_some_and(|v| v.iter().any(|&b| b)) {
                    for (_, t) in &mut sub { *t = true; }
                }
                return Some(sub);
            }
        }
        if skip_fallback {
            return None;
        }
        let fb = fallback?;
        let fb = unwrap_braces(trim(fb));
        let mut res = self.substitute(fb, get_var, depth + 1)?;
        if head_tainted {
            for (_, t) in &mut res { *t = true; }
        }
        Some(res)
    }

    fn eval_env(
        &mut self,
        args: &[Token],
        get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
        depth: usize,
    ) -> Option<Vec<Tagged>> {
        let (name, indexed, fallback) = crate::values::reference(args)?;
        if !indexed {
            if let Some(tok) = crate::values::env_value(name) {
                return Some(vec![(tok, false)]);
            }
        }
        let fb = fallback?;
        self.substitute(trim(fb), get_var, depth + 1)
    }

    fn eval_attr(
        &mut self,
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
        let head_sub = if contains_subst(head) {
            self.substitute(head, get_var, depth + 1).map(|v| untag(&v))
        } else {
            Some(head.to_vec())
        };
        let Some((attr_name, attr_type)) = head_sub.as_deref().and_then(parse_attr_head) else {
            let fb = fallback?;
            return self.substitute(unwrap_braces(trim(fb)), get_var, depth + 1);
        };

        if let Some(at) = self.attr_stack.iter().position(|(name, _)| name == &attr_name) {
            for (_, cyclic) in &mut self.attr_stack[at..] { *cyclic = true; }
            return None;
        }
        if let Some(raw_val) = (self.attr)(&attr_name) {
            match attr_type {
                AttrType::LegacyString | AttrType::RawString => {
                    return Some(vec![(Token::String(raw_val), true)]);
                }
                AttrType::Number => {
                    let toks = tokenize(&raw_val);
                    if let [Token::Number { value, is_integer, has_sign }] = trim(&toks) {
                        return Some(vec![(Token::Number { value: *value, is_integer: *is_integer, has_sign: *has_sign }, true)]);
                    }
                }
                AttrType::Percent => {
                    let toks = tokenize(&raw_val);
                    if let [Token::Number { value, .. }] = trim(&toks) {
                        return Some(vec![(Token::Percentage(*value), true)]);
                    }
                }
                AttrType::Unit(ref unit) => {
                    let toks = tokenize(&raw_val);
                    if let [Token::Number { value, is_integer, has_sign }] = trim(&toks) {
                        return Some(vec![(Token::Dimension { value: *value, unit: unit.clone(), is_integer: *is_integer, has_sign: *has_sign }, true)]);
                    }
                }
                AttrType::Syntax(ref syn) => {
                    let toks = tokenize(&raw_val);
                    let sub_toks = if contains_subst(&toks) {
                        self.attr_stack.push((attr_name, false));
                        let s = self.substitute(&toks, get_var, depth + 1).map(|v| untag(&v));
                        let (_, cyclic) = self.attr_stack.pop()?;
                        if cyclic { None } else { s }
                    } else {
                        Some(toks)
                    };
                    if let Some(sub_toks) = sub_toks {
                        let t = trim(&sub_toks);
                        if matches_attr_syntax(&syn, t) {
                            let res: Vec<Tagged> = if t.is_empty() {
                                vec![(Token::Whitespace, true)]
                            } else {
                                let norm = !matches!(syn, AttrSyntax::Universal);
                                t.iter()
                                    .map(|tok| {
                                        let tok = if norm {
                                            match tok {
                                                Token::Dimension { value, unit, is_integer, has_sign } => Token::Dimension {
                                                    value: *value,
                                                    unit: unit.to_ascii_lowercase(),
                                                    is_integer: *is_integer,
                                                    has_sign: *has_sign,
                                                },
                                                other => other.clone(),
                                            }
                                        } else {
                                            tok.clone()
                                        };
                                        (tok, true)
                                    })
                                    .collect()
                            };
                            return Some(res);
                        }
                    }
                }
            }
        }
        // Missing attribute or failed parse: use fallback, or `""` for raw-string without fallback.
        if let Some(fb) = fallback {
            let fb = unwrap_braces(trim(fb));
            return self.substitute(fb, get_var, depth + 1);
        }
        if matches!(attr_type, AttrType::LegacyString) {
            return Some(vec![(Token::String(String::new()), true)]);
        }
        None
    }
}

/// Pass 1: resolves custom properties with unified `var()` and `attr()` substitution,
/// joint cycle detection, `@property` syntax checks, and per-token `attr()`-taint tracking.
pub(crate) fn resolve_custom_properties<'a, F: Fn(&str) -> Option<String>>(
    seq: impl Iterator<Item = (&'a Prepared, Stage)>,
    parent: &Arc<CustomProperties>,
    registry: &Registry,
    if_env: crate::if_fn::IfEnv<'_>,
    attr: &F,
) -> (Arc<CustomProperties>, TaintMap) {
    let base = &registry.base(parent);
    let mut declared: Option<HashMap<String, Vec<(Arc<Vec<Token>>, Stage)>>> = None;
    for (p, st) in seq {
        if let Prepared::Custom(name, tokens) = p {
            declared
                .get_or_insert_with(HashMap::new)
                .entry(name.clone())
                .or_default()
                .push((tokens.clone(), st));
        }
    }
    let Some(declared) = declared else {
        return (base.clone(), HashMap::new());
    };
    let mut resolver = CustomResolver {
        base,
        parent,
        registry,
        if_env,
        declared: &declared,
        attr,
        done: HashMap::new(),
        visiting: Vec::new(),
        cyclic: Vec::new(),
        visited_this_root: Vec::new(),
    };
    let mut map: CustomProperties = (**base).clone();
    let mut taint_map: TaintMap = HashMap::new();
    for name in declared.keys() {
        resolver.visited_this_root.clear();
        match resolver.resolve(name) {
            Some((v, taint)) => {
                map.insert(name.clone(), v);
                if let Some(t) = taint {
                    taint_map.insert(name.clone(), t);
                }
            }
            None => {
                map.remove(name);
            }
        }
    }
    (Arc::new(map), taint_map)
}

type ResolvedVar = (Arc<Vec<Token>>, Option<Arc<Vec<bool>>>);

struct CustomResolver<'a, F: Fn(&str) -> Option<String>> {
    base: &'a CustomProperties,
    parent: &'a CustomProperties,
    registry: &'a Registry,
    if_env: crate::if_fn::IfEnv<'a>,
    declared: &'a HashMap<String, Vec<(Arc<Vec<Token>>, Stage)>>,
    attr: &'a F,
    done: HashMap<String, Option<ResolvedVar>>,
    visiting: Vec<String>,
    cyclic: Vec<String>,
    visited_this_root: Vec<String>,
}

impl<'a, F: Fn(&str) -> Option<String>> CustomResolver<'a, F> {
    fn resolve(&mut self, name: &str) -> Option<ResolvedVar> {
        if let Some(at) = self.visiting.iter().position(|n| n == name) {
            let on_cycle: Vec<String> = self.visiting[at..].to_vec();
            for n in on_cycle {
                if !self.cyclic.contains(&n) {
                    self.cyclic.push(n);
                }
            }
            return None;
        }
        if let Some(r) = self.done.get(name) {
            // Re-explore a previously cyclic node at most once per top-level root so overlapping
            // or deeper secondary cycles back to an ancestor in `visiting` are still discovered.
            let should_reexplore = r.is_none()
                && !self.visiting.is_empty()
                && self.cyclic.iter().any(|c| c == name)
                && !self.visited_this_root.iter().any(|v| v == name);
            if !should_reexplore {
                return r.clone();
            }
            self.visited_this_root.push(name.to_string());
        }
        let Some(entries) = self.declared.get(name).filter(|v| !v.is_empty()) else {
            return self.base.get(name).cloned().map(|v| (v, None));
        };
        let result = self.resolve_at(name, entries.len() - 1, None);
        if self.visiting.is_empty() || result.is_some() || self.cyclic.is_empty() || self.cyclic.iter().any(|c| c == name) {
            self.done.insert(name.to_string(), result.clone());
        }
        result
    }

    fn resolve_wide(
        &mut self,
        name: &str,
        word: &str,
        st: Stage,
        idx: usize,
        imp_rev_rule: Option<Stage>,
    ) -> Option<Option<ResolvedVar>> {
        let initial = || self.registry.get(name).and_then(|rule| rule.initial.clone()).map(|v| (v, None));
        match word.to_ascii_lowercase().as_str() {
            "initial" => Some(initial()),
            "inherit" => Some(self.parent.get(name).cloned().map(|v| (v, None)).or_else(initial)),
            "unset" => Some(self.base.get(name).cloned().map(|v| (v, None))),
            "revert" => Some(self.resolve_revert(name, st, idx, RevertKind::Origin, imp_rev_rule)),
            "revert-layer" => Some(self.resolve_revert(name, st, idx, RevertKind::Layer, imp_rev_rule)),
            "revert-rule" => Some(self.resolve_revert(name, st, idx, RevertKind::Rule, imp_rev_rule)),
            _ => None,
        }
    }

    fn resolve_revert(
        &mut self,
        name: &str,
        st: Stage,
        idx: usize,
        kind: RevertKind,
        imp_rev_rule: Option<Stage>,
    ) -> Option<ResolvedVar> {
        // CSS Cascade 5 (w3c/csswg-drafts#13916): cycle between `revert-rule !important`
        // in an earlier layer and normal `revert-layer` in a higher layer resolves to `unset`.
        if kind == RevertKind::Layer && !st.important {
            if let Some(ir) = imp_rev_rule {
                if ir.origin == st.origin && ir.context == st.context && st.layer_rank > ir.layer_rank {
                    return self.base.get(name).cloned().map(|v| (v, None));
                }
            }
        }
        let next_ir = if kind == RevertKind::Rule && st.important {
            Some(match imp_rev_rule {
                Some(ir) if ir.origin == st.origin && ir.context == st.context && ir.layer_rank < st.layer_rank => ir,
                _ => st,
            })
        } else {
            imp_rev_rule
        };
        let entries = &self.declared[name];
        let prev = (0..idx).rev().find(|&j| !st.reverts(entries[j].1, kind));
        match prev {
            Some(j) => self.resolve_at(name, j, next_ir),
            None => self.base.get(name).cloned().map(|v| (v, None)),
        }
    }

    fn resolve_at(&mut self, name: &str, idx: usize, imp_rev_rule: Option<Stage>) -> Option<ResolvedVar> {
        let (raw, st) = self.declared[name][idx].clone();
        if let Some(word) = comp_ident(trim(&raw)) {
            if let Some(res) = self.resolve_wide(name, word, st, idx, imp_rev_rule) {
                return res;
            }
        }
        if let Some(at) = self.visiting.iter().position(|n| n == name) {
            let on_cycle: Vec<String> = self.visiting[at..].to_vec();
            for n in on_cycle {
                if !self.cyclic.contains(&n) {
                    self.cyclic.push(n);
                }
            }
            return None;
        }
        let result = if contains_subst(&raw) {
            self.visiting.push(name.to_string());
            let mut sctx = SubstCtx {
                attr: self.attr,
                attr_stack: Vec::new(),
                if_env: Some(self.if_env),
            };
            let substituted = sctx.substitute(&raw, &mut |n| self.resolve(n), 0);
            self.visiting.pop();
            if self.cyclic.iter().any(|n| n == name) {
                None
            } else if let Some(sub) = substituted {
                let toks: Vec<Token> = sub.iter().map(|(t, _)| t.clone()).collect();
                if let Some(word) = comp_ident(trim(&toks)) {
                    if let Some(res) = self.resolve_wide(name, word, st, idx, imp_rev_rule) {
                        return res;
                    }
                }
                let taint_vec: Vec<bool> = sub.iter().map(|(_, b)| *b).collect();
                let taint = taint_vec.iter().any(|&b| b).then(|| Arc::new(taint_vec));
                Some((Arc::new(toks), taint))
            } else {
                None
            }
        } else {
            Some((raw, None))
        };
        match self.registry.get(name) {
            Some(rule) => {
                let forbids_taint_url = matches!(&rule.syntax, Syntax::Typed(alts) if alts.iter().any(|(t, _)| *t == SyntaxType::Url));
                result
                    .filter(|(v, taint)| {
                        if forbids_taint_url && taint.as_deref().is_some_and(|t| t.iter().any(|&b| b)) {
                            return false;
                        }
                        matches_syntax(&rule.syntax, v)
                    })
                    .map(|(v, taint)| {
                        let computed = crate::values_fn::compute_registered_tokens(
                            rule,
                            &v,
                            &self.if_env.length_ctx,
                            self.if_env.color_dark_mode,
                        );
                        let taint = taint.map(|t| {
                            let any = t.iter().any(|&b| b);
                            Arc::new(vec![any; computed.len()])
                        });
                        (Arc::new(computed), taint)
                    })
                    .or_else(|| self.base.get(name).cloned().map(|v| (v, None)))
            }
            None => result,
        }
    }
}

/// Pass 2: substitutes `var()`, `env()`, and `attr()` in a regular property value,
/// enforcing `attr()`-taint URL restrictions.
pub(crate) fn substitute_property_tokens<F: Fn(&str) -> Option<String>>(
    tokens: &[Token],
    custom: &CustomProperties,
    taint_map: &TaintMap,
    if_env: crate::if_fn::IfEnv<'_>,
    attr: &F,
) -> Option<Vec<Token>> {
    substitute_excluding_cycles(tokens, custom, taint_map, if_env, attr, &[])
}

/// A registered length can depend on the very font-size being computed.
/// Track only variable lookups actually performed during substitution.
pub(crate) fn substitute_excluding_cycles<F: Fn(&str) -> Option<String>>(
    tokens: &[Token],
    custom: &CustomProperties,
    taint_map: &TaintMap,
    if_env: crate::if_fn::IfEnv<'_>,
    attr: &F,
    cyclic_vars: &[&str],
) -> Option<Vec<Token>> {
    let mut cyclic = false;
    let mut sctx = SubstCtx { attr, attr_stack: Vec::new(), if_env: Some(if_env) };
    let tagged = sctx.substitute(
        tokens,
        &mut |n| {
            cyclic |= cyclic_vars.contains(&n);
            custom.get(n).cloned().map(|v| (v, taint_map.get(n).cloned()))
        },
        0,
    )?;
    if cyclic || !check_attr_taint(&tagged) {
        return None;
    }
    Some(untag(&tagged))
}
