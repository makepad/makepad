//! `calc()` and the CSS Values 4/5 math functions.
#![forbid(unsafe_code)]

pub use crate::calc_types::{CalcNode, MathFn, RoundStrategy};
pub(crate) use crate::calc_types::{
    extremum_f64, hypot_f64, modulo_f64, progress_f64, sign_f64, CalcType, CalcUnit,
};

use crate::tokenizer::Token;
use crate::values::{unit_extras, unit_to_px_f64, LengthCtx};

pub(crate) use crate::calc_parse_units::{
    angle_degrees_f64, parse_angle, parse_angle_ctx, parse_angle_percentage, parse_flex, parse_integer, parse_length,
    parse_length_percentage, parse_number, parse_number_or_percentage, parse_number_with_pct_base, parse_percentage, parse_resolution,
    parse_time, resolution_dppx_f64, time_seconds_f64,
};

pub(crate) const MAX_CALC_DEPTH: usize = 32;

pub(crate) fn clean_f64(v: f32) -> f64 {
    if v.is_finite() {
        format!("{v}").parse::<f64>().unwrap_or(f64::from(v))
    } else {
        f64::from(v)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CalcVal {
    // Percentages are in pct (100 means 100%). Other units are in val.
    Lin { val: f32, pct: f32, unit: CalcUnit, pct_used: bool },
    Node(CalcNode, CalcUnit, bool),
}

#[derive(Clone)]
struct Expr {
    ty: CalcType,
    terms: CalcNode,
    /// Exact f64 scalar when no unresolved layout percentage is inside `terms`.
    exact: Option<f64>,
}

impl Expr {
    fn scalar(v: f64, ty: CalcType) -> Self {
        let vf = v as f32;
        let (px, percent) = if ty.is_pure_percent() { (0.0, vf) } else { (vf, 0.0) };
        let exact = if ty.pct_hint.is_some() { None } else { Some(v) };
        Self { ty, terms: CalcNode::Value { px, percent }, exact }
    }

    fn magnitude(&self) -> Option<f64> {
        if self.ty.pct_hint.is_some() {
            None
        } else {
            self.exact
        }
    }

    fn scale(self, k: f64) -> Self {
        if k == 1.0 {
            return self;
        }
        if let Some(v) = self.magnitude() {
            return Self::scalar(v * k, self.ty);
        }
        let kf = k as f32;
        let terms = match self.terms {
            CalcNode::Value { px, percent } => CalcNode::Value { px: px * kf, percent: percent * kf },
            CalcNode::Scale(n, prev) => CalcNode::Scale(n, prev * kf),
            n => CalcNode::Scale(Box::new(n), kf),
        };
        Self { ty: self.ty, terms, exact: None }
    }

    fn add(self, rhs: Self, sign: f64) -> Option<Self> {
        let ty = self.ty.combine(rhs.ty)?;
        if ty.pct_hint.is_none() {
            if let (Some(a), Some(b)) = (self.magnitude(), rhs.magnitude()) {
                return Some(Self::scalar(a + b * sign, ty));
            }
        }
        let terms = match (self.terms, rhs.scale(sign).terms) {
            (CalcNode::Value { px, percent }, CalcNode::Value { px: p, percent: q }) =>
                CalcNode::Value { px: px + p, percent: percent + q },
            (a, b) => {
                let mut terms = match a { CalcNode::Sum(v) => v, n => vec![n] };
                terms.push(b);
                CalcNode::Sum(terms)
            }
        };
        Some(Self { ty, terms, exact: None })
    }

    fn product(self, rhs: Self, div: bool) -> Option<Self> {
        let ty = self.ty.product(rhs.ty, div)?;
        // Never scalar-fold products that create pct^2 (e.g. `10% * 10%` later divided by `1px`).
        let can_fold_pct = ty.pct == 0 || (self.ty.pct == 0) != (rhs.ty.pct == 0);
        if ty.pct_hint.is_none() && can_fold_pct {
            if let (Some(a), Some(b)) = (self.magnitude(), rhs.magnitude()) {
                return Some(Self::scalar(if div { a / b } else { a * b }, ty));
            }
        }
        if let Some(b) = rhs.magnitude() {
            if rhs.ty.pct == 0 && !matches!(self.terms, CalcNode::Product(_)) {
                let mut scaled = self.scale(if div { 1.0 / b } else { b });
                scaled.ty = ty;
                if ty.pct_hint.is_some() {
                    scaled.exact = None;
                }
                return Some(scaled);
            }
        }
        if !div {
            if let Some(a) = self.magnitude() {
                if self.ty.pct == 0 && !matches!(rhs.terms, CalcNode::Product(_)) {
                    let mut scaled = rhs.scale(a);
                    scaled.ty = ty;
                    if ty.pct_hint.is_some() {
                        scaled.exact = None;
                    }
                    return Some(scaled);
                }
            }
        }
        let mut factors = match self.terms {
            CalcNode::Product(v) => v,
            n => vec![(n, false)],
        };
        factors.push((rhs.terms, div));
        Some(Self { ty, terms: CalcNode::Product(factors), exact: None })
    }

    fn finish(self) -> Option<CalcVal> {
        let unit = self.ty.to_unit()?;
        let pct_used = self.ty.pct_used;
        if let Some(v) = self.exact {
            let vf = v as f32;
            let (val, pct) = if unit == CalcUnit::Percent { (0.0, vf) } else { (vf, 0.0) };
            return Some(CalcVal::Lin { val, pct, unit, pct_used });
        }
        match self.terms {
            CalcNode::Value { px: val, percent: pct } if unit == CalcUnit::Number && pct != 0.0 => {
                Some(CalcVal::Node(CalcNode::Value { px: val, percent: pct }, unit, pct_used))
            }
            CalcNode::Value { px: val, percent: pct } => Some(CalcVal::Lin { val, pct, unit, pct_used }),
            n if matches!(unit, CalcUnit::Length | CalcUnit::Percent | CalcUnit::LengthPercent | CalcUnit::Angle | CalcUnit::AnglePercent | CalcUnit::Number) => {
                if unit == CalcUnit::Number && !n.has_percent() {
                    Some(CalcVal::Lin { val: n.resolve(0.0), pct: 0.0, unit, pct_used })
                } else {
                    Some(CalcVal::Node(n, unit, pct_used))
                }
            }
            _ => None,
        }
    }
}

/// Shared grammar for computed calculations and specified-value serialization.
/// Each mode decides how to combine terms and which dimensions it accepts.
pub(crate) struct MathParser<'a, M> {
    pub(crate) t: &'a [Token],
    pub(crate) pos: usize,
    depth: usize,
    pub(crate) mode: M,
}

pub(crate) fn math_constant(lower: &str) -> Option<f64> {
    Some(match lower {
        "pi" => std::f64::consts::PI,
        "e" => std::f64::consts::E,
        "infinity" => f64::INFINITY,
        "-infinity" => f64::NEG_INFINITY,
        "nan" => f64::NAN,
        _ => return None,
    })
}

impl<'a, M> MathParser<'a, M> {
    pub(crate) fn new(t: &'a [Token], mode: M) -> Self {
        Self { t, pos: 0, depth: 0, mode }
    }

    pub(crate) fn skip_ws(&mut self) {
        while let Some(Token::Whitespace) = self.t.get(self.pos) {
            self.pos += 1;
        }
    }

    pub(crate) fn next_token(&mut self) -> Option<&'a Token> {
        self.skip_ws();
        let tok = self.t.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    /// Leave unspaced plus/minus tokens unconsumed so the enclosing grammar rejects them.
    pub(crate) fn sum_op(&mut self) -> Option<char> {
        self.skip_ws();
        let Token::Delim(op @ ('+' | '-')) = self.t.get(self.pos)? else { return None };
        if self.t.get(self.pos.checked_sub(1)?) != Some(&Token::Whitespace)
            || self.t.get(self.pos + 1) != Some(&Token::Whitespace) {
            return None;
        }
        self.pos += 1;
        Some(*op)
    }

    pub(crate) fn product_op(&mut self) -> Option<char> {
        self.skip_ws();
        let Token::Delim(op @ ('*' | '/')) = self.t.get(self.pos)? else { return None };
        self.pos += 1;
        Some(*op)
    }

    /// Enter one function or parenthesized expression, retaining the opening
    /// token's index for source-sensitive random() and anchor() arguments.
    pub(crate) fn call<T>(&mut self, tok: &Token, parse: impl FnOnce(&mut Self, &str, usize) -> Option<T>) -> Option<T> {
        if self.depth >= MAX_CALC_DEPTH { return None; }
        let name = match tok {
            Token::Function(s) => s.to_ascii_lowercase(),
            Token::LeftParen => "calc".to_owned(),
            _ => return None,
        };
        let open = self.pos - 1;
        self.depth += 1;
        self.skip_ws();
        let result = parse(self, &name, open);
        self.depth -= 1;
        result
    }

    /// As in CSS Syntax, the end of input implicitly closes a function.
    pub(crate) fn close(&mut self) -> Option<()> {
        self.skip_ws();
        match self.t.get(self.pos) {
            Some(Token::RightParen) => self.pos += 1,
            None => {}
            _ => return None,
        }
        Some(())
    }

    pub(crate) fn args<T>(&mut self, mut parse: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let mut args = Vec::new();
        loop {
            args.push(parse(self)?);
            self.skip_ws();
            if self.t.get(self.pos) != Some(&Token::Comma) { break; }
            self.pos += 1;
        }
        self.close()?;
        Some(args)
    }

    /// Only a standalone "none" is a missing bound, and the middle value is required.
    pub(crate) fn clamp<T>(&mut self, sum: impl Fn(&mut Self) -> Option<T>) -> Option<(Option<T>, T, Option<T>)> {
        let mut args = self.args(|p| {
            p.skip_ws();
            if matches!(p.t.get(p.pos), Some(Token::Ident(s)) if s.eq_ignore_ascii_case("none")) {
                let save = p.pos;
                p.pos += 1;
                p.skip_ws();
                if matches!(p.t.get(p.pos), Some(Token::Comma | Token::RightParen) | None) {
                    return Some(None);
                }
                p.pos = save;
            }
            Some(Some(sum(p)?))
        })?;
        if args.len() != 3 { return None; }
        let hi = args.pop()?;
        let mid = args.pop()??;
        Some((args.pop()?, mid, hi))
    }

    pub(crate) fn options(&mut self, name: &str) -> Option<(RoundStrategy, bool)> {
        let mut strategy = RoundStrategy::Nearest;
        let mut progress_clamp = true;
        if let Some(Token::Ident(s)) = self.t.get(self.pos) {
            if name == "round" {
                strategy = match s.to_ascii_lowercase().as_str() {
                    "nearest" => RoundStrategy::Nearest,
                    "up" => RoundStrategy::Up,
                    "down" => RoundStrategy::Down,
                    "to-zero" => RoundStrategy::ToZero,
                    _ => return Some((strategy, progress_clamp)),
                };
                self.pos += 1;
                if self.next_token()? != &Token::Comma { return None; }
            } else if name == "progress" && s.eq_ignore_ascii_case("no-clamp") {
                progress_clamp = false;
                self.pos += 1;
            }
        }
        Some((strategy, progress_clamp))
    }
}

struct Computed<'a> {
    ctx: &'a LengthCtx,
    allow_size: bool,
}

impl MathParser<'_, Computed<'_>> {
    fn parse_sum(&mut self) -> Option<Expr> {
        let mut acc = self.parse_product()?;
        while let Some(op) = self.sum_op() {
            acc = acc.add(self.parse_product()?, if op == '-' { -1.0 } else { 1.0 })?;
        }
        Some(acc)
    }

    fn parse_product(&mut self) -> Option<Expr> {
        let mut acc = self.parse_value()?;
        while let Some(op) = self.product_op() {
            acc = acc.product(self.parse_value()?, op == '/')?;
        }
        Some(acc)
    }

    fn parse_value(&mut self) -> Option<Expr> {
        let tok = self.next_token()?;
        match tok {
            Token::Integer { value, overflow, .. } => Some(Expr::scalar(Token::integer_number(*value, overflow.as_deref()), CalcType::NUMBER)),
            Token::Number { value, .. } => Some(Expr::scalar(clean_f64(*value), CalcType::NUMBER)),
            Token::Percentage(v) => Some(Expr::scalar(clean_f64(*v), CalcType::PERCENT)),
            Token::Dimension { value, unit, .. } => {
                let cv = clean_f64(*value);
                if let Some(px) = unit_to_px_f64(cv, unit, self.mode.ctx) {
                    Some(Expr::scalar(px, CalcType::LENGTH))
                } else if let Some(deg) = angle_degrees_f64(cv, unit) {
                    Some(Expr::scalar(deg, CalcType::ANGLE))
                } else if let Some(sec) = time_seconds_f64(cv, unit) {
                    Some(Expr::scalar(sec, CalcType::TIME))
                } else if unit.eq_ignore_ascii_case("fr") {
                    Some(Expr::scalar(cv, CalcType::FLEX))
                } else {
                    Some(Expr::scalar(resolution_dppx_f64(cv, unit)?, CalcType::RESOLUTION))
                }
            }
            Token::Ident(name) if self.mode.allow_size && name.eq_ignore_ascii_case("size") => {
                Some(Expr { ty: CalcType::LENGTH, terms: CalcNode::Size, exact: None })
            }
            Token::Ident(name) => Some(Expr::scalar(math_constant(&name.to_ascii_lowercase())?, CalcType::NUMBER)),
            _ => self.call(tok, Self::parse_function),
        }
    }

    fn parse_function(&mut self, name: &str, open: usize) -> Option<Expr> {
        match name {
            "random" => {
                let sharing = crate::random_fn::take_sharing(self.t, open, &mut self.pos)?;
                let args = self.args(Self::parse_sum)?;
                let anon = || format!("ua-anon-{}", crate::tokenizer::serialize(&self.t[open..self.pos]));
                random_expr(args, &sharing, anon)
            }
            "sibling-index" | "sibling-count" | "range-index" => {
                self.close()?;
                let ex = unit_extras();
                let value = if name == "range-index" {
                    f64::from(ex.range_index)
                } else {
                    let counts = crate::TreeCountCtx {
                        element_key: None,
                        sibling_index: ex.sibling_index.unwrap_or(1),
                        sibling_count: ex.sibling_count.unwrap_or(1),
                    };
                    crate::resolve_tree_count_fn(name, counts)?
                };
                Some(Expr::scalar(value, CalcType::NUMBER))
            }
            "calc-mix" => eval_calc_mix(self.args(Self::mix_item)?),
            "clamp" => {
                let (lo, mid, hi) = self.clamp(Self::parse_sum)?;
                match (lo, hi) {
                    (None, None) => Some(mid),
                    (None, Some(h)) => aggregate("min", vec![mid, h]),
                    (Some(l), None) => aggregate("max", vec![l, mid]),
                    (Some(l), Some(h)) => aggregate("max", vec![l, aggregate("min", vec![mid, h])?]),
                }
            }
            _ => {
                let (strategy, progress_clamp) = self.options(name)?;
                function(name, self.args(Self::parse_sum)?, strategy, progress_clamp)
            }
        }
    }

    fn mix_item(&mut self) -> Option<(Expr, Option<f64>)> {
        let val = self.parse_sum()?;
        self.skip_ws();
        let weight = match self.t.get(self.pos) {
            Some(Token::Percentage(p)) => {
                let w = clean_f64(*p);
                if !(0.0..=100.0).contains(&w) { return None; }
                self.pos += 1;
                Some(w)
            }
            Some(Token::Function(_)) => {
                let w_expr = self.parse_value()?;
                if !w_expr.ty.is_pure_percent() { return None; }
                Some(w_expr.magnitude()?.clamp(0.0, 100.0))
            }
            _ => None,
        };
        Some((val, weight))
    }
}

/// `random( <random-value-sharing>?, min, max, step? )` (CSS Values 5 §10.6).
fn random_expr(args: Vec<Expr>, sharing: &crate::random_fn::RandomSharing, anon: impl FnOnce() -> String) -> Option<Expr> {
    if !(2..=3).contains(&args.len()) {
        return None;
    }
    let ty = args.iter().try_fold(args[0].ty, |u, a| u.combine(a.ty))?;
    ty.to_unit()?;
    let ua = matches!(sharing.scope, crate::random_fn::RandomScope::Auto | crate::random_fn::RandomScope::Property
        | crate::random_fn::RandomScope::PropertyIndex).then(anon);
    let u = crate::random_fn::base_value(sharing, unit_extras().random_element, ua.as_deref());
    if ty.pct_hint.is_none() && !ty.is_pure_percent() && args.iter().all(|arg| arg.magnitude().is_some()) {
        let v = crate::random_fn::random_value(args[0].magnitude()?, args[1].magnitude()?,
            args.get(2).and_then(Expr::magnitude), u);
        return Some(Expr::scalar(v, ty));
    }
    let mut args = args.into_iter().map(|arg| arg.terms);
    let bounds = Box::new((args.next()?, args.next()?, args.next()));
    let terms = CalcNode::Random { fixed: u, bounds };
    Some(Expr { ty, terms, exact: None })
}

fn aggregate(name: &str, mut args: Vec<Expr>) -> Option<Expr> {
    let ty = args.iter().try_fold(args.first()?.ty, |u, a| u.combine(a.ty))?;
    // Single-argument `min(x)` / `max(x)` simplifies directly to `x` (CSS Values 4 §10.8).
    if args.len() == 1 && matches!(name, "min" | "max") {
        let mut one = args.pop()?;
        one.ty = ty;
        return Some(one);
    }
    // CSS Values 4 §10.8: multi-arg `min()`/`max()` over pure percentages cannot be folded
    // before used-value time because the percentage basis may be negative.
    let pure_pct_minmax = matches!(name, "min" | "max") && ty.is_pure_percent() && args.len() > 1;
    if ty.pct_hint.is_none() && !pure_pct_minmax && args.iter().all(|a| a.magnitude().is_some()) {
        let vs = args.iter().filter_map(Expr::magnitude);
        let v = match name {
            "hypot" => vs.fold(0.0, hypot_f64),
            _ => vs.reduce(|a, b| extremum_f64(a, b, name == "min"))?,
        };
        return Some(Expr::scalar(v, ty));
    }
    let nodes: Vec<CalcNode> = args
        .into_iter()
        .map(|a| {
            // Preserve `-0.0` sign bit on pure `0%` inside multi-arg `min()`/`max()` so
            // computed serialization emits `0%` instead of `0px` (while `resolve()` & `PartialEq` stay identical).
            if pure_pct_minmax && matches!(a.terms, CalcNode::Value { px: 0.0, percent: 0.0 }) {
                CalcNode::Value { px: 0.0, percent: -0.0 }
            } else {
                a.terms
            }
        })
        .collect();
    let terms = match name { "min" => CalcNode::Min(nodes), "max" => CalcNode::Max(nodes), _ => CalcNode::Hypot(nodes) };
    Some(Expr { ty, terms, exact: None })
}

/// Omitted percentages share the remainder. Keep their original order when summing,
/// including when the weights need normalization or every item has zero weight.
pub(crate) fn mix_weights<T, W>(
    items: &[(T, Option<W>)],
    percentage: impl Fn(&W) -> Option<f64>,
) -> Option<(Vec<f64>, f64)> {
    let mut weights = Vec::with_capacity(items.len());
    let mut omitted = 0;
    for (_, weight) in items {
        weights.push(match weight {
            Some(w) => percentage(w)?,
            None => {
                omitted += 1;
                0.0
            }
        });
    }
    if omitted != 0 {
        let given: f64 = weights.iter().sum();
        let fill = (100.0 - given).max(0.0) / omitted as f64;
        for ((_, weight), w) in items.iter().zip(&mut weights) {
            if weight.is_none() {
                *w = fill;
            }
        }
    }
    let total = weights.iter().sum();
    Some((weights, total))
}

fn eval_calc_mix(items: Vec<(Expr, Option<f64>)>) -> Option<Expr> {
    let first_ty = items.first()?.0.ty;
    let combined_ty = items.iter().try_fold(first_ty, |u, (e, _)| u.combine(e.ty))?;
    let (weights, total_w) = mix_weights(&items, |w| Some(*w))?;
    if total_w == 0.0 {
        return Some(Expr::scalar(0.0, first_ty));
    }
    let denom = total_w.max(100.0);
    let mut acc: Option<Expr> = None;
    for ((expr, _), w) in items.into_iter().zip(weights) {
        if w == 0.0 {
            continue;
        }
        let scaled = expr.scale(w / denom);
        acc = match acc {
            None => Some(scaled),
            Some(prev) => Some(prev.add(scaled, 1.0)?),
        };
    }
    let mut out = acc.unwrap_or_else(|| Expr::scalar(0.0, combined_ty));
    if out.ty.pct_hint.is_none() && combined_ty.pct_hint.is_some() {
        out.ty = combined_ty;
    }
    Some(out)
}

/// Whether `name` is a math function `function` evaluates.
pub(crate) fn is_math_function(name: &str) -> bool {
    const NAMES: &[&str] = &["calc", "-webkit-calc", "-moz-calc", "calc-mix", "min", "max", "clamp", "hypot", "abs", "sign", "round", "mod",
        "rem", "progress", "sibling-index", "sibling-count", "range-index", "random"];
    NAMES.iter().chain(MathFn::NAMES).any(|k| name.eq_ignore_ascii_case(k))
}

fn function(name: &str, mut args: Vec<Expr>, strategy: RoundStrategy, progress_clamp: bool) -> Option<Expr> {
    let n = args.len();
    match (name, n) {
        ("calc" | "-webkit-calc" | "-moz-calc", 1) => return args.pop(),
        ("min" | "max" | "hypot", _) => return aggregate(name, args),
        ("progress", 3) => {
            let to = args.pop()?;
            let from = args.pop()?;
            let val = args.pop()?;
            let unified = val.ty.combine(from.ty)?.combine(to.ty)?;
            unified.to_unit()?;
            let out_ty = CalcType { pct_hint: unified.pct_hint, pct_used: unified.pct_used, ..CalcType::NUMBER };
            if unified.pct_hint.is_none() {
                if let (Some(v), Some(f), Some(t)) = (val.magnitude(), from.magnitude(), to.magnitude()) {
                    return Some(Expr::scalar(progress_f64(v, f, t, progress_clamp), out_ty));
                }
            }
            // Dynamic percentage progress: `(val - from) / (to - from)` clamped if needed.
            let num = val.add(from.clone(), -1.0)?;
            let den = to.add(from, -1.0)?;
            let mut ratio = num.product(den, true)?;
            ratio.ty = out_ty;
            if progress_clamp {
                let lo = Expr::scalar(0.0, CalcType::NUMBER);
                let hi = Expr::scalar(1.0, CalcType::NUMBER);
                return aggregate("max", vec![lo, aggregate("min", vec![ratio, hi])?]);
            }
            return Some(ratio);
        }
        ("abs" | "sign", 1) => {
            let a = args.pop()?;
            let ty = if name == "sign" {
                CalcType { pct_hint: a.ty.pct_hint, pct_used: a.ty.pct_used, ..CalcType::NUMBER }
            } else {
                a.ty
            };
            if let Some(v) = a.magnitude() {
                return Some(Expr::scalar(if name == "sign" { sign_f64(v) } else { v.abs() }, ty));
            }
            let a = Box::new(a.terms);
            let terms = if name == "sign" { CalcNode::Sign(a) } else { CalcNode::Abs(a) };
            return Some(Expr { ty, terms, exact: None });
        }
        ("round" | "mod" | "rem", 2) | ("round", 1) => {
            let b = if n == 2 { args.pop()? } else { Expr::scalar(1.0, CalcType::NUMBER) };
            let a = args.pop()?;
            let ty = a.ty.combine(b.ty)?;
            if ty.pct_hint.is_none() {
                if let (Some(x), Some(y)) = (a.magnitude(), b.magnitude()) {
                    let v = match name {
                        "round" => strategy.apply_f64(x, y),
                        "mod" => modulo_f64(x, y),
                        _ => x % y,
                    };
                    return Some(Expr::scalar(v, ty));
                }
            }
            let (x, y) = (Box::new(a.terms), Box::new(b.terms));
            let terms = match name {
                "round" => CalcNode::Round(strategy, x, y),
                "mod" => CalcNode::Mod(x, y),
                _ => CalcNode::Rem(x, y),
            };
            return Some(Expr { ty, terms, exact: None });
        }
        _ => {}
    }
    let f = MathFn::parse(name, n)?;
    let b = if n == 2 { args.pop()? } else { Expr::scalar(f.default_rhs(), CalcType::NUMBER) };
    let mut a = args.pop()?;
    let pct_used = a.ty.pct_used || b.ty.pct_used;
    let pct_hint = match (a.ty.pct_hint, b.ty.pct_hint) {
        (Some(x), Some(y)) if x != y => return None,
        (x, y) => x.or(y),
    };
    let num_ty = CalcType { pct_hint, pct_used, ..CalcType::NUMBER };
    let ang_ty = CalcType { pct_hint, pct_used, ..CalcType::ANGLE };
    let ty = match f {
        MathFn::Sqrt | MathFn::Exp | MathFn::Log | MathFn::Pow if a.ty.is_number() && b.ty.is_number() => num_ty,
        MathFn::Sin | MathFn::Cos | MathFn::Tan if a.ty.is_number() || a.ty.is_angle() => {
            if a.ty.angle == 1 { a = a.scale(std::f64::consts::PI / 180.0); }
            num_ty
        }
        MathFn::Asin | MathFn::Acos | MathFn::Atan if a.ty.is_number() => ang_ty,
        MathFn::Atan2 if a.ty.combine(b.ty).is_some() => ang_ty,
        _ => return None,
    };
    if a.ty.pct_hint.is_none() && b.ty.pct_hint.is_none() {
        if let (Some(x), Some(y)) = (a.magnitude(), b.magnitude()) {
            return Some(Expr::scalar(f.eval_f64(x, y), ty));
        }
    }
    Some(Expr { ty, terms: CalcNode::Math(f, Box::new(a.terms), Box::new(b.terms)), exact: None })
}

/// Parse an entire sizing calculation. A bare number (including zero) has the wrong type.
pub(crate) fn size_sum(t: &[Token], ctx: &LengthCtx, allow_size: bool) -> Option<CalcNode> {
    let mut parser = MathParser::new(t, Computed { ctx, allow_size });
    let value = parser.parse_sum()?;
    parser.skip_ws();
    (parser.pos == t.len() && matches!(value.ty.to_unit()?,
        CalcUnit::Length | CalcUnit::Percent | CalcUnit::LengthPercent)).then_some(value.terms)
}

/// Evaluates a component that is one math function.
pub(crate) fn parse_calc(c: &[Token], ctx: &LengthCtx) -> Option<CalcVal> {
    if !matches!(c.first(), Some(Token::Function(_))) {
        return None;
    }
    let mut p = MathParser::new(c, Computed { ctx, allow_size: false });
    let v = p.parse_value()?;
    if p.pos < c.len() {
        return None;
    }
    v.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::tokenize;

    #[test]
    fn computed_and_specified_math_share_argument_and_operator_rules() {
        let ctx = LengthCtx::default();
        for (css, valid) in [
            ("calc(1 + 2 * 3)", true), ("calc(1+ 2)", false), ("calc(1 +2)", false),
            ("round(up, 2.1, 1)", true), ("round(up 2.1, 1)", false),
            ("clamp(none, 2, none)", true), ("clamp(0, none, 2)", false),
            ("progress(no-clamp 3, 0, 2)", true), ("progress(no-clamp, 3, 0, 2)", false),
            ("calc-mix(2 50%, 4 50%)", true), ("min(1,,2)", false),
            ("mod(13, 5", true), ("sibling-index(1)", false),
            ("log(e)", true), ("log(27, 3)", true), ("log(2, 3, 5)", false),
            ("pow(2)", false), ("pow(2, 3)", true), ("sqrt(1, 2)", false),
            ("sin(pi)", true), ("cos(0, 0)", false), ("exp(1, 2)", false),
        ] {
            let tokens = tokenize(css);
            assert_eq!(parse_number(&tokens, &ctx).is_some(), valid, "{css}");
            assert_eq!(crate::calc_serialize::serialize_math_fn(&tokens).is_some(), valid, "{css}");
        }
    }

    #[test]
    fn typed_math_functions() {
        let ctx = LengthCtx::default();
        for (css, expected) in [
            ("calc(100px / 25px)", 4.0), ("calc(1turn / 90deg)", 4.0), ("calc(1.5)", 1.5),
            ("mod(-7, 3)", 2.0), ("mod(7, -3)", -2.0), ("rem(-7, 3)", -1.0),
            ("round(to-zero, -7, 5)", -5.0), ("round(-2.5)", -2.0), ("round(down, -7, 5)", -10.0),
            ("sin(30deg)", 0.5), ("cos(pi)", -1.0), ("tan(0)", 0.0), ("sqrt(16)", 4.0),
            ("pow(2, 10)", 1024.0), ("sign(-3px)", -1.0), ("sign(0px)", 0.0), ("exp(0)", 1.0),
            ("log(e)", 1.0), ("log(8, 2)", 3.0), ("calc(PI)", std::f32::consts::PI),
            ("progress(100px, 0px, 100px)", 1.0), ("progress(50px, 0px, 100px)", 0.5),
        ] {
            assert!(parse_number(&tokenize(css), &ctx).is_some_and(|v| (v - expected).abs() < 1e-5), "{css}");
        }
        for (css, expected) in [
            ("atan2(1, 1)", 45.0), ("atan2(1px, -1px)", 135.0), ("asin(1)", 90.0),
            ("acos(1)", 0.0), ("atan(1)", 45.0), ("calc(45deg * 2)", 90.0),
            ("clamp(0turn, max(30deg, 50grad), 1turn)", 45.0),
        ] {
            assert_eq!(parse_angle(&tokenize(css)), Some(expected), "{css}");
        }
        for (css, expected) in [
            ("round(up, 7px, 5px)", 10.0), ("hypot(3px, 4px)", 5.0), ("abs(-3px)", 3.0),
            ("clamp(none, 30px, 33px)", 30.0), ("clamp(40px, 30px, none)", 40.0),
        ] {
            assert_eq!(parse_length(&tokenize(css), &ctx), Some(expected), "{css}");
        }
        assert!(crate::validate_declaration("transform", "rotate(calc(45deg * 2)) skewX(atan2(1, 1))").is_some());
        assert!(crate::validate_declaration("background-image", "linear-gradient(calc(45deg + 45deg), red, blue)").is_some());
        assert_eq!(parse_number(&tokenize("calc(-INFINITY)"), &ctx), Some(f32::NEG_INFINITY));
        assert!(parse_number(&tokenize("min(nan, infinity)"), &ctx).unwrap().is_nan());
        assert!(parse_number(&tokenize("calc(1px / 0px)"), &ctx).unwrap().is_infinite());
        for css in ["calc(1px + 1)", "calc(1px * 1px)", "calc(1deg + 0px)",
            "pow(1px, 2)", "sin(10%)", "sqrt(1, 2)", "round(1px)", "atan2(1px, 1deg)"] {
            assert!(parse_calc(&tokenize(css), &ctx).is_none(), "{css}");
        }
        assert!(parse_length(&tokenize("round(1px, 2%)"), &ctx).is_none());
        assert!(parse_length_percentage(&tokenize("round(1px, 2%)"), &ctx).is_some());
        for (css, small, large) in [
            ("abs(25% - 5px)", 2.5, 5.0), ("calc(3px * sign(25% - 5px))", -3.0, 3.0),
            ("mod(25% - 5px, 4px)", 1.5, 1.0), ("rem(25% - 5px, 4px)", -2.5, 1.0),
            ("round(25% - 1px, 5% + 1px)", 1.5, 9.0), ("calc(50% * sign(25% - 5px))", -5.0, 20.0),
        ] {
            let lp = parse_length_percentage(&tokenize(css), &ctx).unwrap();
            assert!(lp.has_percent() && (lp.resolve(10.0), lp.resolve(40.0)) == (small, large), "{css}");
        }
        let mixed = parse_length_percentage(&tokenize("calc(40px + 10% - 20% / 2)"), &ctx).unwrap();
        assert_eq!(mixed.resolve_opt(None), None);
        assert_eq!(mixed.resolve_opt(Some(100.0)), Some(40.0));
        assert_eq!(crate::cascade::non_negative(mixed).resolve_opt(None), None);
        assert_eq!(parse_length_percentage(&tokenize("calc(40px)"), &ctx).unwrap().resolve_opt(None), Some(40.0));
        for n in [MAX_CALC_DEPTH, MAX_CALC_DEPTH + 1] {
            let css = format!("{}1{}", "calc(".repeat(n), ")".repeat(n));
            assert_eq!(parse_number(&tokenize(&css), &ctx).is_some(), n == MAX_CALC_DEPTH);
        }
    }
}
