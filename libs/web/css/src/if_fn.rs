//! CSS Values 5 `if()` inline conditional evaluation (`style(...)`, `media(...)`,
//! `supports(...)`, `else`, range queries, `@property`-typed comparison, cycle
//! detection, and `attr()`-taint propagation).
#![forbid(unsafe_code)]

use crate::attr::{contains_subst, Lookup, SubstCtx, Tagged};
use crate::calc::{parse_calc, CalcUnit, CalcVal};
use crate::color::ColorCtx;
use crate::color_rcs::parse_parsed_color;
use crate::media::{parse_feature_condition, parse_media_query_list, MediaCmp, StyleRange};
use crate::registered::{Multiplier, Registry, Syntax, SyntaxType};
use crate::shorthand::trim;
use crate::style::{CustomProperties, ViewportCtx};
use crate::tokenizer::{block_end, find_top_level, serialize, split_top_level, Token};
use crate::values::{comp_ident, only_component, valid_free_form, LengthCtx};
use std::borrow::Cow;

/// Ambient context for evaluating `if()` conditions (`media()`, `style()`, `supports()`).
#[derive(Clone, Copy)]
pub(crate) struct IfEnv<'a> {
    pub viewport: ViewportCtx,
    /// Conditional rules inside a custom function use its caller's containers.
    pub container: Option<&'a dyn Fn(&crate::parser::ContainerRule) -> bool>,
    pub color: ColorCtx,
    pub registry: &'a Registry,
    /// Within a function, nested references start in its definition's tree.
    pub function_scope: Option<crate::function::FunctionScope<'a>>,
    pub parent_custom: &'a CustomProperties,
    pub parent_taint: &'a [String],
    pub length_ctx: LengthCtx,
}

impl<'a> IfEnv<'a> {
    pub(crate) fn for_rule(mut self, context: usize, registry: &'a Registry) -> Self {
        if matches!(context, 2 | 3) {
            self.function_scope = Some(crate::function::FunctionScope {
                local: &registry.functions, parent: Some(&self.registry.functions),
            });
        }
        self.registry = registry;
        self
    }
}

/// Splits one branch into `(condition, value)` at the first top-level `:`.
fn split_branch_colon(branch: &[Token]) -> Option<(&[Token], &[Token])> {
    let colon = find_top_level(branch, 0, |t| *t == Token::Colon);
    Some((trim(&branch[..colon]), branch.get(colon + 1..)?))
}

/// Parse all branches before evaluating any of them. Only a trailing branch can be empty.
fn branches(args: &[Token], require_closed: bool) -> Option<Vec<(&[Token], &[Token])>> {
    let mut parts = split_top_level(args, Token::Semicolon).peekable();
    let mut branches = Vec::new();
    while let Some(branch) = parts.next() {
        if trim(branch).is_empty() && parts.peek().is_none() {
            break;
        }
        let (cond, val) = split_branch_colon(branch)?;
        if cond.is_empty() || find_top_level(cond, 0, |t| *t == Token::Delim('!')) < cond.len()
            || !valid_free_form(val, true, require_closed) {
            return None;
        }
        branches.push((cond, val));
    }
    (!branches.is_empty()).then_some(branches)
}

/// Validates `if(...)` syntax at parse time (CSS Values 5 §5.1).
pub(crate) fn valid_if_args(args: &[Token], require_closed: bool) -> bool {
    let Some(branches) = branches(args, require_closed) else { return false };
    branches.iter().all(|(cond, _)| valid_if_cond_syntax(cond, require_closed))
}

fn valid_if_cond_syntax(cond: &[Token], require_closed: bool) -> bool {
    let cond = trim(cond);
    if comp_ident(cond).is_some_and(|w| w.eq_ignore_ascii_case("else")) {
        return true;
    }
    let Some(items) = parse_bool_items(cond, require_closed) else { return false };
    !items.is_empty()
}

#[derive(Clone, Copy)]
enum BoolItem<'a> {
    Parens(&'a [Token]),
    Fn(&'a str, &'a [Token]),
    Word(&'a str),
}

fn parse_bool_items(v: &[Token], require_closed: bool) -> Option<Vec<BoolItem<'_>>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < v.len() {
        match &v[i] {
            Token::Whitespace => i += 1,
            Token::LeftParen | Token::Function(_) => {
                let end = block_end(v, i);
                if require_closed && end >= v.len() {
                    return None;
                }
                let inner = &v[i + 1..end.min(v.len())];
                out.push(match &v[i] {
                    Token::Function(n) => BoolItem::Fn(n, inner),
                    _ => BoolItem::Parens(inner),
                });
                i = (end + 1).min(v.len());
            }
            Token::Ident(w) => {
                out.push(BoolItem::Word(w));
                i += 1;
            }
            _ => return None,
        }
    }
    Some(out)
}

fn trim_leading_ws(mut t: &[Token]) -> &[Token] {
    while let [Token::Whitespace, rest @ ..] = t {
        t = rest;
    }
    t
}

fn sub_top_level_cond<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    cond: &[Token],
    get_var: &mut Lookup<'_>,
    depth: usize,
) -> Option<(Vec<Token>, bool)> {
    let mut out = Vec::with_capacity(cond.len());
    let mut tainted = false;
    let mut i = 0;
    while i < cond.len() {
        match &cond[i] {
            Token::Function(f)
                if f.eq_ignore_ascii_case("var")
                    || f.eq_ignore_ascii_case("attr")
                    || f.eq_ignore_ascii_case("env")
                    || f.eq_ignore_ascii_case("if") =>
            {
                let end = block_end(cond, i);
                let slice_end = (end + 1).min(cond.len());
                let sub = sctx.substitute(&cond[i..slice_end], get_var, depth + 1)?;
                for (t, b) in sub {
                    tainted |= b;
                    out.push(t);
                }
                i = slice_end;
            }
            Token::LeftParen | Token::LeftBracket | Token::LeftBrace | Token::Function(_) => {
                let end = (block_end(cond, i) + 1).min(cond.len());
                out.extend_from_slice(&cond[i..end]);
                i = end;
            }
            tok => {
                out.push(tok.clone());
                i += 1;
            }
        }
    }
    Some((out, tainted))
}

/// Evaluates an `if(...)` call inside `SubstCtx::substitute`.
pub(crate) fn eval_if<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    args: &[Token],
    get_var: &mut Lookup<'_>,
    depth: usize,
) -> Option<Vec<Tagged>> {
    let parsed_branches = branches(args, false)?;
    let mut any_cond_tainted = false;
    for (cond, val) in parsed_branches {
        let cond_owned;
        let cond_eval = if cond.iter().any(|t| matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("var") || f.eq_ignore_ascii_case("attr") || f.eq_ignore_ascii_case("env") || f.eq_ignore_ascii_case("if") || f.starts_with("--"))) {
            match sub_top_level_cond(sctx, cond, get_var, depth) {
                Some((v, t)) => {
                    any_cond_tainted |= t;
                    cond_owned = v;
                    trim(&cond_owned)
                }
                None => continue,
            }
        } else {
            cond
        };
        let matched = if comp_ident(cond_eval).is_some_and(|w| w.eq_ignore_ascii_case("else")) {
            true
        } else {
            let (m, tainted) = eval_if_cond(sctx, cond_eval, get_var, depth + 1);
            if tainted {
                any_cond_tainted = true;
            }
            m
        };
        if matched {
            let early = crate::random_fn::named_early(trim_leading_ws(val));
            let val_trimmed: &[Token] = &early;
            let mut sub = if val_trimmed.is_empty() {
                Vec::new()
            } else {
                sctx.substitute(val_trimmed, get_var, depth + 1)?
            };
            if any_cond_tainted {
                for (_, t) in &mut sub {
                    *t = true;
                }
            }
            return Some(sub);
        }
    }
    None
}

/// Evaluates a top-level `<if-condition>` (`style(...)`, `media(...)`, `supports(...)`, boolean ops).
fn eval_if_cond<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    cond: &[Token],
    get_var: &mut Lookup<'_>,
    depth: usize,
) -> (bool, bool) {
    let Some(items) = parse_bool_items(trim(cond), false) else { return (false, false) };
    eval_bool_expr(&items, &mut |item| match item {
        BoolItem::Parens(inner) => eval_if_cond(sctx, inner, get_var, depth + 1),
        BoolItem::Fn(name, inner) if name.eq_ignore_ascii_case("style") => {
            eval_style_query(sctx, inner, get_var, depth + 1)
        }
        BoolItem::Fn(name, inner) if name.eq_ignore_ascii_case("media") => {
            let Some(env) = sctx.if_env else { return (false, false) };
            let t = trim(inner);
            if t.is_empty() {
                return (false, false);
            }
            let mut wrapped = Vec::with_capacity(t.len() + 2);
            wrapped.push(Token::LeftParen);
            wrapped.extend_from_slice(t);
            wrapped.push(Token::RightParen);
            let matched = parse_feature_condition(&wrapped)
                .eval(&|f| f.matches(&env.viewport))
                .unwrap_or_else(|| {
                    let mql = parse_media_query_list(t);
                    !mql.queries.is_empty() && mql.matches(&env.viewport)
                });
            (matched, false)
        }
        BoolItem::Fn(name, inner) if name.eq_ignore_ascii_case("supports") => {
            (crate::cssom::eval_supports_import(inner).unwrap_or(false), false)
        }
        _ => (false, false),
    })
}

fn eval_bool_expr(
    items: &[BoolItem<'_>],
    eval_atom: &mut dyn FnMut(BoolItem<'_>) -> (bool, bool),
) -> (bool, bool) {
    match items {
        [] => (false, false),
        [BoolItem::Word(w), op] if w.eq_ignore_ascii_case("not") && !matches!(op, BoolItem::Word(_)) => {
            let (v, t) = eval_atom(*op);
            (!v, t)
        }
        [first, rest @ ..] => {
            if matches!(first, BoolItem::Word(_)) || rest.len() % 2 != 0 {
                return (false, false);
            }
            let mut op_and: Option<bool> = None;
            for pair in rest.chunks(2) {
                let BoolItem::Word(w) = pair[0] else { return (false, false) };
                if matches!(pair[1], BoolItem::Word(_)) {
                    return (false, false);
                }
                let is_and = if w.eq_ignore_ascii_case("and") {
                    true
                } else if w.eq_ignore_ascii_case("or") {
                    false
                } else {
                    return (false, false);
                };
                if op_and.is_some_and(|prev| prev != is_and) {
                    return (false, false);
                }
                op_and = Some(is_and);
            }
            let (mut val, mut tainted) = eval_atom(*first);
            let is_and = op_and.unwrap_or(true);
            for pair in rest.chunks(2) {
                let (rv, rt) = eval_atom(pair[1]);
                tainted |= rt;
                val = if is_and { val && rv } else { val || rv };
            }
            (val, tainted)
        }
    }
}

/// Evaluates `style(<style-query>)` (CSS Containment 3 / Values 5).
fn eval_style_query<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    tokens: &[Token],
    get_var: &mut Lookup<'_>,
    depth: usize,
) -> (bool, bool) {
    let t = trim(tokens);
    if t.is_empty() {
        return (false, false);
    }
    // Check boolean combinators (`not (...)`, `(...) and (...)`, `(...) or (...)`).
    if let Some(items) = parse_bool_items(t, false) {
        let is_bool_comb = match items.as_slice() {
            [BoolItem::Word(w), BoolItem::Parens(_)] if w.eq_ignore_ascii_case("not") => true,
            [BoolItem::Parens(_), rest @ ..] if !rest.is_empty() => true,
            [BoolItem::Parens(_)] => true,
            _ => false,
        };
        if is_bool_comb {
            return eval_bool_expr(&items, &mut |item| match item {
                BoolItem::Parens(inner) => eval_style_query(sctx, inner, get_var, depth + 1),
                _ => (false, false),
            });
        }
    }
    // Single style feature: `--prop: val`, `--prop`, or range query `<lhs> <op> <rhs>`.
    if let Some((lhs, rhs)) = split_branch_colon(t) {
        return eval_style_decl(sctx, lhs, trim(rhs), get_var, depth + 1);
    }
    if let Some(res) = try_eval_range(sctx, t, get_var, depth + 1) {
        return res;
    }
    if let [Token::Ident(name)] = t {
        if name.starts_with("--") {
            let resolved = get_var(name);
            let Some((val, taint)) = resolved else { return (false, false) };
            let tainted = taint.as_deref().is_some_and(|v| v.iter().any(|&b| b));
            // An empty token stream is a valid value. A registered property
            // can also have a non-empty initial value.
            let initial = sctx.if_env.is_some_and(|env| env.registry.get(name)
                .and_then(|rule| rule.initial.as_deref())
                .is_some_and(|init| compare_prop_values(name, trim(&val), trim(init), env)));
            return (!initial, tainted);
        }
    }
    (false, false)
}

/// Borrow literal style operands. Substitution owns the resulting tokens
/// and propagates attribute taint even when a comparison fails.
fn style_value<'a, F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    tokens: &'a [Token],
    get_var: &mut Lookup<'_>,
    depth: usize,
    tainted: &mut bool,
) -> Option<Cow<'a, [Token]>> {
    if !contains_subst(tokens) { return Some(Cow::Borrowed(tokens)); }
    let tagged = sctx.substitute(tokens, get_var, depth + 1)?;
    Some(Cow::Owned(tagged.into_iter().map(|(token, taint)| {
        *tainted |= taint;
        token
    }).collect()))
}

fn eval_style_decl<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    lhs: &[Token],
    rhs: &[Token],
    get_var: &mut Lookup<'_>,
    depth: usize,
) -> (bool, bool) {
    let [Token::Ident(prop)] = lhs else { return (false, false) };
    if !prop.starts_with("--") {
        return (false, false);
    }
    let resolved = get_var(prop);
    let mut tainted = resolved
        .as_ref()
        .and_then(|(_, t)| t.as_deref())
        .is_some_and(|v| v.iter().any(|&b| b));

    let Some(rhs_sub) = style_value(sctx, rhs, get_var, depth, &mut tainted) else { return (false, tainted) };
    let rhs_t = trim(&rhs_sub);

    // Handle CSS-wide keywords on RHS (`initial`, `inherit`, `unset`).
    if let Some(word) = comp_ident(rhs_t) {
        let lower = word.to_ascii_lowercase();
        if let Some(meant) = crate::function::local_keyword(prop, word) {
            let lhs = resolved.as_ref().map(|(v, _)| serialize(trim(v)).trim().to_owned());
            return (lhs == meant.map(|v| serialize(trim(&v)).trim().to_owned()), tainted);
        }
        if let Some(env) = sctx.if_env {
            let reg = env.registry.get(prop);
            let initial_val = reg.and_then(|r| r.initial.as_ref());
            let parent_val = env.parent_custom.get(prop);
            let lhs_toks = resolved.as_ref().map(|(v, _)| trim(v));
            let eq_opt = |a: Option<&[Token]>, b: Option<&[Token]>| match (a, b) {
                (None, None) => true,
                (Some(x), Some(y)) => compare_prop_values(prop, x, y, env),
                _ => false,
            };
            let target = match lower.as_str() {
                "initial" => Some(initial_val),
                "unset" if reg.is_some_and(|r| !r.inherits) => Some(initial_val),
                "inherit" | "unset" => Some(parent_val.or(initial_val)),
                _ => None,
            };
            if let Some(target) = target {
                return (eq_opt(lhs_toks, target.map(|v| trim(v))), tainted);
            }
        }
    }

    let Some((lhs_val, _)) = resolved else { return (false, tainted) };
    let lhs_t = trim(&lhs_val);
    if let Some(env) = sctx.if_env {
        (compare_prop_values(prop, lhs_t, rhs_t, env), tainted)
    } else {
        (serialize(lhs_t).trim() == serialize(rhs_t).trim(), tainted)
    }
}

fn compare_prop_values(prop: &str, lhs: &[Token], rhs: &[Token], env: IfEnv<'_>) -> bool {
    // A function's parameter or local shadows a registration of its name.
    let local = crate::function::local_syntax(prop);
    if let Some(syntax) = local.as_ref().or_else(|| env.registry.get(prop).map(|r| &r.syntax)) {
        if let Some(eq) = compare_by_syntax(syntax, lhs, rhs, env) {
            return eq;
        }
    }
    serialize(lhs).trim() == serialize(rhs).trim()
}

fn compare_by_syntax(syn: &Syntax, lhs: &[Token], rhs: &[Token], env: IfEnv<'_>) -> Option<bool> {
    let Syntax::Typed(alts) = syn else { return None };
    let ctx = &env.length_ctx;
    let near = |parse: fn(&[Token], &LengthCtx) -> Option<f32>, tolerance: f32| {
        parse(lhs, ctx).zip(parse(rhs, ctx)).map(|(a, b)| (a - b).abs() < tolerance)
    };
    for (ty, mult) in alts {
        if *mult != Multiplier::One {
            continue;
        }
        let res = match ty {
            SyntaxType::Length => near(crate::values::parse_length, 1e-4),
            SyntaxType::Number => near(crate::values::parse_number, 1e-5),
            SyntaxType::Angle => near(crate::values::parse_angle_ctx, 1e-4),
            SyntaxType::Time => near(crate::calc::parse_time, 1e-5),
            SyntaxType::Resolution => near(crate::calc::parse_resolution, 1e-4),
            SyntaxType::Integer => {
                crate::calc::parse_integer(lhs, ctx)
                    .zip(crate::calc::parse_integer(rhs, ctx))
                    .map(|(a, b)| a == b)
            }
            SyntaxType::Percentage | SyntaxType::LengthPercentage => {
                crate::values::parse_length_percentage(lhs, ctx)
                    .zip(crate::values::parse_length_percentage(rhs, ctx))
                    .map(|(a, b)| a == b)
            }
            SyntaxType::Color => {
                // CSS Color 4 §12 compares powerless components as missing.
                let comparable = |tokens: &[Token]| {
                    let mut color = parse_parsed_color(tokens, env.color)?;
                    if color.value.powerless_polar_hue() { color.serial_missing[2] = true; }
                    Some(color.serialize_computed())
                };
                comparable(lhs).zip(comparable(rhs)).map(|(a, b)| a == b)
            }
            SyntaxType::String => match (lhs, rhs) {
                ([Token::String(a)], [Token::String(b)]) => Some(a == b),
                _ => None,
            },
            SyntaxType::Keyword(wanted) => match (comp_ident(lhs), comp_ident(rhs)) {
                (Some(a), Some(b)) if a == wanted && b == wanted => Some(true),
                _ => None,
            },
            _ => None,
        };
        if res.is_some() {
            return res;
        }
    }
    None
}

fn try_eval_range<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    t: &[Token],
    get_var: &mut Lookup<'_>,
    depth: usize,
) -> Option<(bool, bool)> {
    let range = StyleRange::parse(t)?;
    let ctx = sctx.if_env.map_or_else(LengthCtx::default, |e| e.length_ctx);
    let mut tainted = false;
    let mut evaluate = |operand: &[Token]| {
        // Each random() in a condition gets its own caching name within the property.
        let op = crate::random_fn::named_early(operand);
        if let Some(name) = comp_ident(&op).filter(|n| n.starts_with("--")) {
            let (value, taint) = get_var(name)?;
            tainted |= taint.as_deref().is_some_and(|bits| bits.iter().any(|&b| b));
            return eval_range_operand(&value, &ctx);
        }
        let value = style_value(sctx, &op, get_var, depth, &mut tainted)?;
        eval_range_operand(&value, &ctx)
    };
    let Some(mut left) = evaluate(range.first) else { return Some((false, tainted)) };
    let mut ok = true;
    for (cmp, operand) in range.rest {
        // Even a failed comparison must visit the remaining dependencies.
        let Some(right) = evaluate(operand) else { return Some((false, tainted)) };
        let ((a, ua), (b, ub)) = (left, right);
        let units_match = ua == ub
            || (ua == CalcUnit::Number && a == 0.0 && ub == CalcUnit::Length)
            || (ub == CalcUnit::Number && b == 0.0 && ua == CalcUnit::Length);
        ok &= units_match && match cmp {
            MediaCmp::Eq => (a - b).abs() <= 1e-4,
            _ => crate::media::compare(a, cmp, b),
        };
        left = right;
    }
    Some((ok, tainted))
}

fn eval_range_operand(t: &[Token], ctx: &LengthCtx) -> Option<(f32, CalcUnit)> {
    let c = only_component(t)?;
    match c {
        [Token::Number { value, .. }] => Some((*value, CalcUnit::Number)),
        [Token::Percentage(p)] => Some((*p, CalcUnit::Percent)),
        [Token::Dimension { .. }] => {
            if let Some(l) = crate::values::parse_length(c, ctx) {
                return Some((l, CalcUnit::Length));
            }
            if let Some(a) = crate::values::parse_angle_ctx(c, ctx) {
                return Some((a, CalcUnit::Angle));
            }
            if let Some(tm) = crate::calc::parse_time(c, ctx) {
                return Some((tm, CalcUnit::Time));
            }
            crate::calc::parse_resolution(c, ctx).map(|r| (r, CalcUnit::Resolution))
        }
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { val, pct, unit, .. } => match unit {
                CalcUnit::Percent => Some((pct, CalcUnit::Percent)),
                CalcUnit::LengthPercent | CalcUnit::AnglePercent => None,
                other => Some((val, other)),
            },
            _ => None,
        },
        _ => None,
    }
}
