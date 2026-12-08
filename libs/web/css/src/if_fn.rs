//! CSS Values 5 `if()` inline conditional evaluation (`style(...)`, `media(...)`,
//! `supports(...)`, `else`, range queries, `@property`-typed comparison, cycle
//! detection, and `attr()`-taint propagation).
#![forbid(unsafe_code)]

use crate::attr::{contains_subst, untag, SubstCtx, Tagged};
use crate::calc::{parse_calc, CalcUnit, CalcVal};
use crate::color::ColorCtx;
use crate::color_rcs::parse_parsed_color;
use crate::media::{parse_feature_condition, parse_media_query_list};
use crate::registered::{Multiplier, Registry, Syntax, SyntaxType};
use crate::shorthand::trim;
use crate::style::{CustomProperties, ViewportCtx};
use crate::tokenizer::{block_end, serialize, Token};
use crate::values::{comp_ident, split_components, valid_free_form, LengthCtx};
use makepad_web_types::Color;
use std::sync::Arc;

/// Ambient context for evaluating `if()` conditions (`media()`, `style()`, `supports()`).
#[derive(Clone, Copy)]
pub(crate) struct IfEnv<'a> {
    pub viewport: ViewportCtx,
    pub color_dark_mode: bool,
    pub registry: &'a Registry,
    pub parent_custom: &'a CustomProperties,
    pub parent_taint: &'a [String],
    pub length_ctx: LengthCtx,
}

/// Splits `args` at top-level `;` tokens into branches, dropping an empty trailing segment.
fn split_branches(args: &[Token]) -> Vec<&[Token]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            Token::LeftParen | Token::LeftBracket | Token::LeftBrace | Token::Function(_) => {
                i = block_end(args, i) + 1;
            }
            Token::Semicolon => {
                out.push(&args[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < args.len() && !trim(&args[start..]).is_empty() {
        out.push(&args[start..]);
    }
    out
}

/// Splits one branch into `(condition, value)` at the first top-level `:`.
fn split_branch_colon(branch: &[Token]) -> Option<(&[Token], &[Token])> {
    let mut i = 0;
    while i < branch.len() {
        match branch[i] {
            Token::LeftParen | Token::LeftBracket | Token::LeftBrace | Token::Function(_) => {
                i = block_end(branch, i) + 1;
            }
            Token::Colon => return Some((trim(&branch[..i]), &branch[i + 1..])),
            _ => i += 1,
        }
    }
    None
}

fn has_top_level_bang(tokens: &[Token]) -> bool {
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i] {
            Token::LeftParen | Token::LeftBracket | Token::LeftBrace | Token::Function(_) => {
                i = block_end(tokens, i) + 1;
            }
            Token::Delim('!') => return true,
            _ => i += 1,
        }
    }
    false
}

/// Validates `if(...)` syntax at parse time (CSS Values 5 §5.1).
pub(crate) fn valid_if_args(args: &[Token], require_closed: bool) -> bool {
    let branches = split_branches(args);
    if branches.is_empty() {
        return false;
    }
    for b in branches {
        let Some((cond, val)) = split_branch_colon(b) else { return false };
        if cond.is_empty() || has_top_level_bang(cond) || has_top_level_bang(val) {
            return false;
        }
        if !valid_if_cond_syntax(cond, require_closed) {
            return false;
        }
        if !valid_free_form(val, true, require_closed) {
            return false;
        }
    }
    true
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
    get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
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
    get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
    depth: usize,
) -> Option<Vec<Tagged>> {
    let branches = split_branches(args);
    if branches.is_empty() {
        return None;
    }
    let mut parsed_branches = Vec::with_capacity(branches.len());
    for b in branches {
        let (cond, val) = split_branch_colon(b)?;
        if cond.is_empty() || has_top_level_bang(cond) || has_top_level_bang(val) || !valid_free_form(val, true, false) {
            return None;
        }
        parsed_branches.push((cond, val));
    }
    let mut any_cond_tainted = false;
    for (cond, val) in parsed_branches {
        let cond_owned;
        let cond_eval = if cond.iter().any(|t| matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("var") || f.eq_ignore_ascii_case("attr") || f.eq_ignore_ascii_case("env") || f.eq_ignore_ascii_case("if"))) {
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
    get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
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
    get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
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
            let non_empty = !trim(&val).is_empty();
            return (non_empty, tainted);
        }
    }
    (false, false)
}

fn eval_style_decl<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    lhs: &[Token],
    rhs: &[Token],
    get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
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

    // Substitute `var()`/`attr()`/`if()` in RHS.
    let rhs_sub = if contains_subst(rhs) {
        match sctx.substitute(rhs, get_var, depth + 1) {
            Some(tagged) => {
                if tagged.iter().any(|(_, b)| *b) {
                    tainted = true;
                }
                untag(&tagged)
            }
            None => return (false, tainted),
        }
    } else {
        rhs.to_vec()
    };
    let rhs_t = trim(&rhs_sub);

    // Handle CSS-wide keywords on RHS (`initial`, `inherit`, `unset`).
    if let Some(word) = comp_ident(rhs_t) {
        let lower = word.to_ascii_lowercase();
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
            match lower.as_str() {
                "initial" => return (eq_opt(lhs_toks, initial_val.map(|v| trim(v))), tainted),
                "inherit" => {
                    let target = parent_val.or(initial_val).map(|v| trim(v));
                    return (eq_opt(lhs_toks, target), tainted);
                }
                "unset" => {
                    let inherits = reg.map_or(true, |r| r.inherits);
                    let target = if inherits { parent_val.or(initial_val) } else { initial_val }.map(|v| trim(v));
                    return (eq_opt(lhs_toks, target), tainted);
                }
                _ => {}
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
    if let Some(rule) = env.registry.get(prop) {
        if let Some(eq) = compare_by_syntax(&rule.syntax, lhs, rhs, env) {
            return eq;
        }
    }
    serialize(lhs).trim() == serialize(rhs).trim()
}

fn compare_by_syntax(syn: &Syntax, lhs: &[Token], rhs: &[Token], env: IfEnv<'_>) -> Option<bool> {
    let Syntax::Typed(alts) = syn else { return None };
    let ctx = &env.length_ctx;
    for (ty, mult) in alts {
        if *mult != Multiplier::One {
            continue;
        }
        let res = match ty {
            SyntaxType::Length => {
                crate::values::parse_length(lhs, ctx)
                    .zip(crate::values::parse_length(rhs, ctx))
                    .map(|(a, b)| (a - b).abs() < 1e-4)
            }
            SyntaxType::Number => {
                crate::values::parse_number(lhs, ctx)
                    .zip(crate::values::parse_number(rhs, ctx))
                    .map(|(a, b)| (a - b).abs() < 1e-5)
            }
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
            SyntaxType::Angle => {
                crate::values::parse_angle_ctx(lhs, ctx)
                    .zip(crate::values::parse_angle_ctx(rhs, ctx))
                    .map(|(a, b)| (a - b).abs() < 1e-4)
            }
            SyntaxType::Time => {
                crate::calc::parse_time(lhs, ctx)
                    .zip(crate::calc::parse_time(rhs, ctx))
                    .map(|(a, b)| (a - b).abs() < 1e-5)
            }
            SyntaxType::Resolution => {
                crate::calc::parse_resolution(lhs, ctx)
                    .zip(crate::calc::parse_resolution(rhs, ctx))
                    .map(|(a, b)| (a - b).abs() < 1e-4)
            }
            SyntaxType::Color => {
                let cc = ColorCtx { current: Color::BLACK, dark_mode: env.viewport.dark_mode };
                parse_parsed_color(lhs, cc)
                    .zip(parse_parsed_color(rhs, cc))
                    .map(|(a, b)| a.serialize_computed() == b.serialize_computed())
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

#[derive(Clone, Copy)]
enum CmpOp { Eq, Lt, Le, Gt, Ge }

fn try_eval_range<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    t: &[Token],
    get_var: &mut dyn FnMut(&str) -> Option<(Arc<Vec<Token>>, Option<Arc<Vec<bool>>>)>,
    depth: usize,
) -> Option<(bool, bool)> {
    // Split top-level tokens into operands separated by `<`, `<=`, `>`, `>=`, `=`.
    let mut operands: Vec<&[Token]> = Vec::new();
    let mut ops: Vec<CmpOp> = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < t.len() {
        match t[i] {
            Token::LeftParen | Token::LeftBracket | Token::LeftBrace | Token::Function(_) => {
                i = block_end(t, i) + 1;
            }
            Token::Delim(c @ ('<' | '>' | '=')) => {
                operands.push(trim(&t[start..i]));
                let (op, step) = match (c, t.get(i + 1)) {
                    ('<', Some(Token::Delim('='))) => (CmpOp::Le, 2),
                    ('>', Some(Token::Delim('='))) => (CmpOp::Ge, 2),
                    ('<', _) => (CmpOp::Lt, 1),
                    ('>', _) => (CmpOp::Gt, 1),
                    _ => (CmpOp::Eq, 1),
                };
                ops.push(op);
                i += step;
                start = i;
            }
            _ => i += 1,
        }
    }
    if ops.is_empty() {
        return None;
    }
    operands.push(trim(&t[start..]));
    if operands.iter().any(|o| o.is_empty()) {
        return Some((false, false));
    }
    let ctx = sctx.if_env.map_or_else(LengthCtx::default, |e| e.length_ctx);
    let mut tainted = false;
    let mut vals: Vec<(f32, CalcUnit)> = Vec::with_capacity(operands.len());
    for op in operands {
        // Each `random()` in a condition gets its own caching name within the property.
        let early = crate::random_fn::named_early(op);
        let op: &[Token] = &early;
        let resolved: Vec<Token> = if let [Token::Ident(name)] = op {
            if name.starts_with("--") {
                let Some((v, tnt)) = get_var(name) else { return Some((false, tainted)) };
                if tnt.as_deref().is_some_and(|x| x.iter().any(|&b| b)) {
                    tainted = true;
                }
                (*v).clone()
            } else {
                op.to_vec()
            }
        } else if contains_subst(op) {
            let Some(tagged) = sctx.substitute(op, get_var, depth + 1) else { return Some((false, tainted)) };
            if tagged.iter().any(|(_, b)| *b) {
                tainted = true;
            }
            untag(&tagged)
        } else {
            op.to_vec()
        };
        let Some(v) = eval_range_operand(trim(&resolved), &ctx) else { return Some((false, tainted)) };
        vals.push(v);
    }
    let mut ok = true;
    for (idx, op) in ops.iter().enumerate() {
        let ((a, ua), (b, ub)) = (vals[idx], vals[idx + 1]);
        let units_match = ua == ub
            || (ua == CalcUnit::Number && a == 0.0 && ub == CalcUnit::Length)
            || (ub == CalcUnit::Number && b == 0.0 && ua == CalcUnit::Length);
        if !units_match || a.is_nan() || b.is_nan() {
            ok = false;
            break;
        }
        let pass = match op {
            CmpOp::Eq => (a - b).abs() <= 1e-4,
            CmpOp::Lt => a < b,
            CmpOp::Le => a <= b,
            CmpOp::Gt => a > b,
            CmpOp::Ge => a >= b,
        };
        if !pass {
            ok = false;
            break;
        }
    }
    Some((ok, tainted))
}

fn eval_range_operand(t: &[Token], ctx: &LengthCtx) -> Option<(f32, CalcUnit)> {
    let comps = split_components(t);
    let [c] = comps.as_slice() else { return None };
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
