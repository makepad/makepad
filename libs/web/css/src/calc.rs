//! `calc()` and the CSS Values 4/5 math functions.

pub use crate::calc_types::{CalcNode, MathFn, RoundStrategy};
pub(crate) use crate::calc_types::{
    extremum_f64, hypot_f64, modulo_f64, progress_f64, sign_f64, CalcType, CalcUnit,
};

use crate::tokenizer::Token;
use crate::values::{unit_extras, unit_to_px, unit_to_px_f64, LengthCtx, LengthPercentage};
use std::sync::Arc;

pub(crate) const MAX_CALC_DEPTH: usize = 32;

fn clean_f64(v: f32) -> f64 {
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

struct CalcParser<'a> {
    t: &'a [Token],
    pos: usize,
    depth: usize,
    ctx: &'a LengthCtx,
    allow_size: bool,
}

impl<'a> CalcParser<'a> {
    fn skip_ws(&mut self) {
        while let Some(Token::Whitespace) = self.t.get(self.pos) {
            self.pos += 1;
        }
    }

    fn parse_sum(&mut self) -> Option<Expr> {
        let mut acc = self.parse_product()?;
        loop {
            self.skip_ws();
            let sign = match self.t.get(self.pos) {
                Some(Token::Delim('+')) => 1.0,
                Some(Token::Delim('-')) => -1.0,
                _ => break,
            };
            let ws = |i: usize| self.t.get(i) == Some(&Token::Whitespace);
            if self.pos == 0 || !ws(self.pos - 1) || !ws(self.pos + 1) {
                return None;
            }
            self.pos += 1;
            let rhs = self.parse_product()?;
            acc = acc.add(rhs, sign)?;
        }
        Some(acc)
    }

    fn parse_product(&mut self) -> Option<Expr> {
        let mut acc = self.parse_value()?;
        loop {
            self.skip_ws();
            match self.t.get(self.pos) {
                Some(Token::Delim(op @ ('*' | '/'))) => {
                    let div = *op == '/';
                    self.pos += 1;
                    acc = acc.product(self.parse_value()?, div)?;
                }
                _ => break,
            }
        }
        Some(acc)
    }

    fn parse_args(&mut self) -> Option<Vec<Expr>> {
        let mut args = Vec::new();
        loop {
            args.push(self.parse_sum()?);
            self.skip_ws();
            match self.t.get(self.pos) {
                Some(Token::Comma) => self.pos += 1,
                None => return Some(args),
                Some(Token::RightParen) => {
                    self.pos += 1;
                    return Some(args);
                }
                _ => return None,
            }
        }
    }

    fn parse_calc_mix_args(&mut self) -> Option<Vec<(Expr, Option<f64>)>> {
        let mut items = Vec::new();
        loop {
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
                    let w = w_expr.magnitude()?;
                    Some(w.clamp(0.0, 100.0))
                }
                _ => None,
            };
            items.push((val, weight));
            self.skip_ws();
            match self.t.get(self.pos) {
                Some(Token::Comma) => self.pos += 1,
                None => return Some(items),
                Some(Token::RightParen) => {
                    self.pos += 1;
                    return Some(items);
                }
                _ => return None,
            }
        }
    }

    fn parse_clamp_args(&mut self) -> Option<Vec<Option<Expr>>> {
        let mut args = Vec::new();
        loop {
            self.skip_ws();
            if matches!(self.t.get(self.pos), Some(Token::Ident(s)) if s.eq_ignore_ascii_case("none")) {
                let save = self.pos;
                self.pos += 1;
                self.skip_ws();
                if matches!(self.t.get(self.pos), Some(Token::Comma | Token::RightParen) | None) {
                    args.push(None);
                } else {
                    self.pos = save;
                    args.push(Some(self.parse_sum()?));
                }
            } else {
                args.push(Some(self.parse_sum()?));
            }
            self.skip_ws();
            match self.t.get(self.pos) {
                Some(Token::Comma) => self.pos += 1,
                None => return Some(args),
                Some(Token::RightParen) => {
                    self.pos += 1;
                    return Some(args);
                }
                _ => return None,
            }
        }
    }

    fn parse_value(&mut self) -> Option<Expr> {
        self.skip_ws();
        let tok = self.t.get(self.pos)?;
        self.pos += 1;
        match tok {
            Token::Number { value, .. } => Some(Expr::scalar(clean_f64(*value), CalcType::NUMBER)),
            Token::Percentage(v) => Some(Expr::scalar(clean_f64(*v), CalcType::PERCENT)),
            Token::Dimension { value, unit, .. } => {
                let cv = clean_f64(*value);
                if let Some(px) = unit_to_px_f64(cv, unit, self.ctx) {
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
            Token::Ident(name) if self.allow_size && name.eq_ignore_ascii_case("size") => {
                Some(Expr { ty: CalcType::LENGTH, terms: CalcNode::Size, exact: None })
            }
            Token::Ident(name) => Some(Expr::scalar(match name.to_ascii_lowercase().as_str() {
                "pi" => std::f64::consts::PI,
                "e" => std::f64::consts::E,
                "infinity" => f64::INFINITY,
                "-infinity" => f64::NEG_INFINITY,
                "nan" => f64::NAN,
                _ => return None,
            }, CalcType::NUMBER)),
            Token::LeftParen | Token::Function(_) if self.depth < MAX_CALC_DEPTH => {
                let name = match tok {
                    Token::Function(s) => s.to_ascii_lowercase(),
                    _ => "calc".to_owned(),
                };
                self.depth += 1;
                self.skip_ws();
                if matches!(name.as_str(), "sibling-index" | "sibling-count") {
                    if matches!(self.t.get(self.pos), Some(Token::RightParen)) {
                        self.pos += 1;
                    } else if self.t.get(self.pos).is_some() {
                        return None;
                    }
                    self.depth -= 1;
                    let ex = unit_extras();
                    let counts = crate::TreeCountCtx {
                        sibling_index: ex.sibling_index.unwrap_or(1),
                        sibling_count: ex.sibling_count.unwrap_or(1),
                    };
                    return Some(Expr::scalar(crate::resolve_tree_count_fn(&name, counts)?, CalcType::NUMBER));
                }
                if name == "calc-mix" {
                    let items = self.parse_calc_mix_args()?;
                    self.depth -= 1;
                    return eval_calc_mix(items);
                }
                if name == "clamp" {
                    let args = self.parse_clamp_args()?;
                    self.depth -= 1;
                    if args.len() != 3 { return None; }
                    let mut it = args.into_iter();
                    let lo = it.next()?;
                    let mid = it.next()??; // middle argument cannot be `none`
                    let hi = it.next()?;
                    return match (lo, hi) {
                        (None, None) => Some(mid),
                        (None, Some(h)) => aggregate("min", vec![mid, h]),
                        (Some(l), None) => aggregate("max", vec![l, mid]),
                        (Some(l), Some(h)) => aggregate("max", vec![l, aggregate("min", vec![mid, h])?]),
                    };
                }
                let mut strategy = RoundStrategy::Nearest;
                let mut progress_clamp = true;
                if name == "round" {
                    if let Some(Token::Ident(s)) = self.t.get(self.pos) {
                        let keyword = match s.to_ascii_lowercase().as_str() {
                            "nearest" => Some(RoundStrategy::Nearest),
                            "up" => Some(RoundStrategy::Up),
                            "down" => Some(RoundStrategy::Down),
                            "to-zero" => Some(RoundStrategy::ToZero),
                            _ => None,
                        };
                        if let Some(s) = keyword {
                            strategy = s;
                            self.pos += 1;
                            self.skip_ws();
                            if self.t.get(self.pos) != Some(&Token::Comma) { return None; }
                            self.pos += 1;
                        }
                    }
                } else if name == "progress" {
                    if let Some(Token::Ident(s)) = self.t.get(self.pos) {
                        if s.eq_ignore_ascii_case("no-clamp") {
                            progress_clamp = false;
                            self.pos += 1;
                            self.skip_ws();
                        }
                    }
                }
                let args = self.parse_args()?;
                self.depth -= 1;
                function(&name, args, strategy, progress_clamp)
            }
            _ => None,
        }
    }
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

fn eval_calc_mix(items: Vec<(Expr, Option<f64>)>) -> Option<Expr> {
    if items.is_empty() {
        return None;
    }
    let first_ty = items[0].0.ty;
    let combined_ty = items.iter().try_fold(first_ty, |u, (e, _)| u.combine(e.ty))?;
    let explicit_sum: f64 = items.iter().filter_map(|(_, w)| *w).sum();
    let missing_cnt = items.iter().filter(|(_, w)| w.is_none()).count();
    let default_w = if missing_cnt > 0 { (100.0 - explicit_sum).max(0.0) / missing_cnt as f64 } else { 0.0 };
    let weights: Vec<f64> = items.iter().map(|(_, w)| w.unwrap_or(default_w)).collect();
    let total_w: f64 = weights.iter().sum();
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
        "rem", "sqrt", "pow", "log", "exp", "sin", "cos", "tan", "asin", "acos", "atan", "atan2", "progress",
        "sibling-index", "sibling-count"];
    NAMES.iter().any(|k| name.eq_ignore_ascii_case(k))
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
    let b = match (name, n) {
        (_, 2) => args.pop()?,
        ("log", 1) => Expr::scalar(std::f64::consts::E, CalcType::NUMBER),
        (_, 1) => Expr::scalar(0.0, CalcType::NUMBER),
        _ => return None,
    };
    let mut a = args.pop()?;
    let pct_used = a.ty.pct_used || b.ty.pct_used;
    let pct_hint = match (a.ty.pct_hint, b.ty.pct_hint) {
        (Some(x), Some(y)) if x != y => return None,
        (x, y) => x.or(y),
    };
    let num_ty = CalcType { pct_hint, pct_used, ..CalcType::NUMBER };
    let ang_ty = CalcType { pct_hint, pct_used, ..CalcType::ANGLE };
    let (f, ty) = match name {
        "sqrt" if n == 1 && a.ty.is_number() => (MathFn::Sqrt, num_ty),
        "pow" if n == 2 && a.ty.is_number() && b.ty.is_number() => (MathFn::Pow, num_ty),
        "log" if (n == 1 || n == 2) && a.ty.is_number() && b.ty.is_number() => (MathFn::Log, num_ty),
        "exp" if n == 1 && a.ty.is_number() => (MathFn::Exp, num_ty),
        "sin" | "cos" | "tan" if n == 1 && (a.ty.is_number() || a.ty.is_angle()) => {
            if a.ty.angle == 1 { a = a.scale(std::f64::consts::PI / 180.0); }
            (match name { "sin" => MathFn::Sin, "cos" => MathFn::Cos, _ => MathFn::Tan }, num_ty)
        }
        "asin" if n == 1 && a.ty.is_number() => (MathFn::Asin, ang_ty),
        "acos" if n == 1 && a.ty.is_number() => (MathFn::Acos, ang_ty),
        "atan" if n == 1 && a.ty.is_number() => (MathFn::Atan, ang_ty),
        "atan2" if n == 2 && a.ty.combine(b.ty).is_some() => (MathFn::Atan2, ang_ty),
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
    let mut parser = CalcParser { t, pos: 0, depth: 0, ctx, allow_size };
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
    let mut p = CalcParser { t: c, pos: 0, depth: 0, ctx, allow_size: false };
    let v = p.parse_value()?;
    if p.pos < c.len() {
        return None;
    }
    v.finish()
}

pub(crate) fn parse_length_percentage(c: &[Token], ctx: &LengthCtx) -> Option<LengthPercentage> {
    match c {
        [Token::Number { value, .. }] if *value == 0.0 => Some(LengthPercentage::Px(0.0)),
        [Token::Dimension { value, unit, .. }] => {
            unit_to_px(*value, unit, ctx).map(LengthPercentage::Px)
        }
        [Token::Percentage(v)] => Some(LengthPercentage::Percent(*v)),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { unit: CalcUnit::Length, val, .. } => Some(LengthPercentage::Px(val)),
            CalcVal::Lin { unit: CalcUnit::Percent, pct, .. } => Some(LengthPercentage::Percent(pct)),
            CalcVal::Lin { unit: CalcUnit::LengthPercent, val, pct, .. } if val == 0.0 && pct != 0.0 =>
                Some(LengthPercentage::Percent(pct)),
            CalcVal::Lin { unit: CalcUnit::LengthPercent, val, pct, .. } =>
                Some(LengthPercentage::Calc(Arc::new(CalcNode::Value { px: val, percent: pct }))),
            CalcVal::Node(n, CalcUnit::Length | CalcUnit::Percent | CalcUnit::LengthPercent, _) =>
                Some(LengthPercentage::Calc(Arc::new(n))),
            _ => None,
        },
        _ => None,
    }
}

/// A length without a percentage part, in pixels.
pub(crate) fn parse_length(c: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match c {
        [Token::Number { value, .. }] if *value == 0.0 => Some(0.0),
        [Token::Dimension { value, unit, .. }] => unit_to_px(*value, unit, ctx),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { unit: CalcUnit::Length, val, pct_used: false, .. } => Some(val),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn parse_number(c: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match c {
        [Token::Number { value, .. }] => Some(*value),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { val, unit: CalcUnit::Number, pct_used: false, .. } => Some(val),
            _ => None,
        },
        _ => None,
    }
}

/// `<number>` that may also resolve `%` against `pct_base` (e.g. `line-height: calc(10% / 1px)`).
pub(crate) fn parse_number_with_pct_base(c: &[Token], ctx: &LengthCtx, pct_base: f32) -> Option<f32> {
    match c {
        [Token::Number { value, .. }] => Some(*value),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { val, unit: CalcUnit::Number, .. } => Some(val),
            CalcVal::Node(n, CalcUnit::Number, _) => Some(n.resolve(pct_base)),
            _ => None,
        },
        _ => None,
    }
}

/// `<number> | <percentage>` (as a 0..1-based number; e.g. `50%` -> `0.5`).
pub(crate) fn parse_number_or_percentage(c: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match c {
        [Token::Number { value, .. }] => Some(*value),
        [Token::Percentage(p)] => Some(*p / 100.0),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { val, unit: CalcUnit::Number, .. } => Some(val),
            CalcVal::Lin { pct, unit: CalcUnit::Percent, .. } => Some(pct / 100.0),
            CalcVal::Node(n, CalcUnit::Percent, _) => Some(n.resolve(100.0) / 100.0),
            _ => None,
        },
        _ => None,
    }
}

/// `<integer>`: rejects literal decimals/scinot (`10.1`, `1e1`), accepts `calc()`
/// rounding half toward `+∞` (CSS Values 4 §10.9).
pub(crate) fn parse_integer(c: &[Token], ctx: &LengthCtx) -> Option<i32> {
    match c {
        [Token::Number { value, is_integer: true, .. }] => Some(*value as i32),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { val, unit: CalcUnit::Number, pct_used: false, .. } => {
                if val.is_nan() {
                    Some(0)
                } else if val == f32::INFINITY {
                    Some(i32::MAX)
                } else if val == f32::NEG_INFINITY {
                    Some(i32::MIN)
                } else {
                    Some((f64::from(val) + 0.5).floor().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
                }
            }
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn angle_degrees_f64(value: f64, unit: &str) -> Option<f64> {
    match unit.to_ascii_lowercase().as_str() {
        "deg" => Some(value), "rad" => Some(value.to_degrees()), "grad" => Some(value * 0.9), "turn" => Some(value * 360.0), _ => None,
    }
}
pub(crate) fn time_seconds_f64(value: f64, unit: &str) -> Option<f64> {
    match unit.to_ascii_lowercase().as_str() { "s" => Some(value), "ms" => Some(value / 1000.0), _ => None }
}
pub(crate) fn resolution_dppx_f64(value: f64, unit: &str) -> Option<f64> {
    match unit.to_ascii_lowercase().as_str() {
        "x" | "dppx" => Some(value), "dpi" => Some(value / 96.0), "dpcm" => Some(value * 2.54 / 96.0), _ => None,
    }
}

/// An angle in degrees, using `ctx` for relative length units inside math functions.
pub(crate) fn parse_angle_ctx(c: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match c {
        [Token::Dimension { value, unit, .. }] => angle_degrees_f64(clean_f64(*value), unit).map(|v| v as f32),
        [Token::Number { value, .. }] if *value == 0.0 => Some(0.0),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { unit: CalcUnit::Angle, val, pct_used: false, .. } => Some(val), _ => None,
        },
        _ => None,
    }
}

/// An angle in degrees with the default length context.
pub(crate) fn parse_angle(c: &[Token]) -> Option<f32> {
    parse_angle_ctx(c, &LengthCtx::default())
}

/// An `<angle-percentage>`: angles stored as `Px(deg)`, percentages as `Percent(pct)`
/// (resolved against a 360deg turn in conic gradients).
pub(crate) fn parse_angle_percentage(c: &[Token], ctx: &LengthCtx) -> Option<LengthPercentage> {
    match c {
        [Token::Percentage(p)] => Some(LengthPercentage::Percent(*p)),
        [Token::Dimension { value, unit, .. }] => angle_degrees_f64(clean_f64(*value), unit).map(|d| LengthPercentage::Px(d as f32)),
        [Token::Number { value, .. }] if *value == 0.0 => Some(LengthPercentage::Px(0.0)),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { unit: CalcUnit::Angle, val, .. } => Some(LengthPercentage::Px(val)),
            CalcVal::Lin { unit: CalcUnit::Percent, pct, .. } => Some(LengthPercentage::Percent(pct)),
            CalcVal::Lin { unit: CalcUnit::AnglePercent, val, pct, .. } => Some(LengthPercentage::Percent(val / 3.6 + pct)),
            CalcVal::Node(n, CalcUnit::Angle, _) => Some(LengthPercentage::Px(n.resolve(360.0))),
            CalcVal::Node(n, CalcUnit::Percent | CalcUnit::AnglePercent, _) =>
                Some(LengthPercentage::Percent(n.resolve(360.0) / 3.6)),
            _ => None,
        },
        _ => None,
    }
}

/// A `<resolution>` in `dppx`.
pub(crate) fn parse_resolution(c: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match c {
        [Token::Dimension { value, unit, .. }] => resolution_dppx_f64(clean_f64(*value), unit).map(|v| v as f32),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { unit: CalcUnit::Resolution, val, pct_used: false, .. } => Some(val), _ => None,
        },
        _ => None,
    }
}

/// A `<time>` in seconds.
pub(crate) fn parse_time(c: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match c {
        [Token::Dimension { value, unit, .. }] => time_seconds_f64(clean_f64(*value), unit).map(|v| v as f32),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { unit: CalcUnit::Time, val, pct_used: false, .. } => Some(val), _ => None,
        },
        _ => None,
    }
}

/// A `<flex>` in `fr`.
pub(crate) fn parse_flex(c: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match c {
        [Token::Dimension { value, unit, .. }] if unit.eq_ignore_ascii_case("fr") => Some(*value),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { unit: CalcUnit::Flex, val, pct_used: false, .. } => Some(val), _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::tokenize;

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
        for n in [MAX_CALC_DEPTH, MAX_CALC_DEPTH + 1] {
            let css = format!("{}1{}", "calc(".repeat(n), ")".repeat(n));
            assert_eq!(parse_number(&tokenize(&css), &ctx).is_some(), n == MAX_CALC_DEPTH);
        }
    }
}
