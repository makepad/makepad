//! `calc()` and the CSS Values 4 math functions.

use crate::tokenizer::Token;
use crate::values::{unit_to_px, LengthCtx, LengthPercentage};
use std::sync::Arc;

const MAX_CALC_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundStrategy { Nearest, Up, Down, ToZero }

impl RoundStrategy {
    fn apply(self, a: f32, step: f32) -> f32 {
        let b = step.abs();
        if b == 0.0 || b.is_nan() || (a.is_infinite() && b.is_infinite()) {
            return f32::NAN;
        }
        if b.is_infinite() && a.is_finite() {
            return match self {
                Self::Up if a > 0.0 => f32::INFINITY,
                Self::Down if a < 0.0 => f32::NEG_INFINITY,
                _ => 0.0f32.copysign(a),
            };
        }
        if a.is_infinite() || a % b == 0.0 {
            return a;
        }
        let q = f64::from(a) / f64::from(b);
        let n = match self {
            Self::Nearest => if q - q.floor() < 0.5 { q.floor() } else { q.ceil() },
            Self::Up => q.ceil(),
            Self::Down => q.floor(),
            Self::ToZero => q.trunc(),
        };
        (n * f64::from(b)) as f32
    }
}

fn modulo(a: f32, b: f32) -> f32 {
    let r = a % b;
    if b.is_infinite() && a.is_sign_negative() != b.is_sign_negative() {
        f32::NAN
    } else if r == 0.0 {
        0.0f32.copysign(b)
    } else if r.is_sign_negative() != b.is_sign_negative() {
        r + b
    } else {
        r
    }
}

fn sign(v: f32) -> f32 {
    if v == 0.0 { v } else { v.signum() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MathFn { Sqrt, Pow, Log, Exp, Sin, Cos, Tan, Asin, Acos, Atan, Atan2 }

impl MathFn {
    fn eval(self, a: f32, b: f32) -> f32 {
        if a.is_nan() || b.is_nan() { return f32::NAN; }
        match self {
            Self::Sqrt => a.sqrt(),
            Self::Pow if a.abs() == 1.0 && b.is_infinite() => f32::NAN,
            Self::Pow => a.powf(b),
            Self::Log if b == 1.0 || b < 0.0 => f32::NAN,
            Self::Log => a.ln() / b.ln(),
            Self::Exp => a.exp(),
            Self::Sin => a.sin(),
            Self::Cos => a.cos(),
            Self::Tan => a.tan(),
            Self::Asin => a.asin().to_degrees(),
            Self::Acos => a.acos().to_degrees(),
            Self::Atan => a.atan().to_degrees(),
            Self::Atan2 => a.atan2(b).to_degrees(),
        }
    }
}

fn extremum(a: f32, b: f32, min: bool) -> f32 {
    if a.is_nan() || b.is_nan() { f32::NAN } else if min { a.min(b) } else { a.max(b) }
}

fn hypot(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() { f32::NAN } else { a.hypot(b) }
}

/// Relative units are already pixels. Only the percentage base is still open.
#[derive(Clone, Debug, PartialEq)]
pub enum CalcNode {
    Value { px: f32, percent: f32 },
    Sum(Vec<CalcNode>),
    Scale(Box<CalcNode>, f32),
    Min(Vec<CalcNode>),
    Max(Vec<CalcNode>),
    Hypot(Vec<CalcNode>),
    Abs(Box<CalcNode>),
    Sign(Box<CalcNode>),
    Mod(Box<CalcNode>, Box<CalcNode>),
    Rem(Box<CalcNode>, Box<CalcNode>),
    Round(RoundStrategy, Box<CalcNode>, Box<CalcNode>),
    Math(MathFn, Box<CalcNode>, Box<CalcNode>),
    /// Each factor after the first either multiplies or divides the running value.
    Product(Vec<(CalcNode, bool)>),
}

impl CalcNode {
    pub fn resolve(&self, base: f32) -> f32 {
        match self {
            Self::Value { px, percent } => px + base * percent / 100.0,
            Self::Sum(v) => v.iter().map(|n| n.resolve(base)).sum(),
            Self::Scale(n, k) => n.resolve(base) * k,
            Self::Min(v) => v.iter().fold(f32::INFINITY, |s, n| extremum(s, n.resolve(base), true)),
            Self::Max(v) => v.iter().fold(f32::NEG_INFINITY, |s, n| extremum(s, n.resolve(base), false)),
            Self::Hypot(v) => v.iter().fold(0.0, |h, n| hypot(h, n.resolve(base))),
            Self::Abs(n) => n.resolve(base).abs(),
            Self::Sign(n) => sign(n.resolve(base)),
            Self::Mod(a, b) => modulo(a.resolve(base), b.resolve(base)),
            Self::Rem(a, b) => a.resolve(base) % b.resolve(base),
            Self::Round(s, a, b) => s.apply(a.resolve(base), b.resolve(base)),
            Self::Math(f, a, b) => f.eval(a.resolve(base), b.resolve(base)),
            Self::Product(v) => v.iter().fold(1.0, |s, (n, div)| {
                if *div { s / n.resolve(base) } else { s * n.resolve(base) }
            }),
        }
    }

    pub fn has_percent(&self) -> bool {
        match self {
            Self::Value { percent, .. } => *percent != 0.0,
            Self::Sum(v) | Self::Min(v) | Self::Max(v) | Self::Hypot(v) => v.iter().any(Self::has_percent),
            Self::Scale(n, _) | Self::Abs(n) | Self::Sign(n) => n.has_percent(),
            Self::Mod(a, b) | Self::Rem(a, b) | Self::Round(_, a, b) | Self::Math(_, a, b) =>
                a.has_percent() || b.has_percent(),
            Self::Product(v) => v.iter().any(|(n, _)| n.has_percent()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CalcUnit { Number, Length, Percent, LengthPercent, Angle }

impl CalcUnit {
    fn combine(self, rhs: Self) -> Option<Self> {
        use CalcUnit::*;
        match (self, rhs) {
            (a, b) if a == b => Some(a),
            (Length | Percent | LengthPercent, Length | Percent | LengthPercent) => Some(LengthPercent),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CalcVal {
    // Percentages are in pct (100 means 100%). Other units are in val.
    Lin { val: f32, pct: f32, unit: CalcUnit },
    Node(CalcNode),
}

// A mixed percentage may occur inside a number-valued subexpression, e.g.
// 1px * sign(20% - 1px). Keep that intermediate type until the whole function
// has been checked. Only length-percentage trees can escape the parser.
struct Expr { unit: CalcUnit, terms: CalcNode }

impl Expr {
    fn scalar(v: f32, unit: CalcUnit) -> Self {
        let (px, percent) = if unit == CalcUnit::Percent { (0.0, v) } else { (v, 0.0) };
        Self { unit, terms: CalcNode::Value { px, percent } }
    }

    fn magnitude(&self) -> Option<f32> {
        match (&self.terms, self.unit) {
            (CalcNode::Value { percent, .. }, CalcUnit::Percent) => Some(*percent),
            (_, CalcUnit::LengthPercent) => None,
            (CalcNode::Value { px, .. }, _) => Some(*px),
            _ => None,
        }
    }

    fn scale(self, k: f32) -> Self {
        if let Some(v) = self.magnitude() { return Self::scalar(v * k, self.unit); }
        let terms = match self.terms {
            CalcNode::Value { px, percent } => CalcNode::Value { px: px * k, percent: percent * k },
            CalcNode::Scale(n, prev) => CalcNode::Scale(n, prev * k),
            n => CalcNode::Scale(Box::new(n), k),
        };
        Self { terms, ..self }
    }

    fn add(self, rhs: Self, sign: f32) -> Option<Self> {
        let unit = self.unit.combine(rhs.unit)?;
        let terms = match (self.terms, rhs.scale(sign).terms) {
            (CalcNode::Value { px, percent }, CalcNode::Value { px: p, percent: q }) =>
                CalcNode::Value { px: px + p, percent: percent + q },
            (a, b) => {
                let mut terms = match a { CalcNode::Sum(v) => v, n => vec![n] };
                terms.push(b);
                CalcNode::Sum(terms)
            }
        };
        Some(Self { unit, terms })
    }

    fn product(self, rhs: Self, div: bool) -> Option<Self> {
        use CalcUnit::*;
        let unit = match (self.unit, rhs.unit, div) {
            (u, Number, _) => u,
            (Number, u, false) => u,
            (Length, Length, true) | (Angle, Angle, true) => Number,
            _ => return None,
        };
        if let Some(b) = rhs.magnitude() {
            if div && b == 0.0 { return None; }
            if let Some(a) = self.magnitude() {
                return Some(Self::scalar(if div { a / b } else { a * b }, unit));
            }
            if rhs.unit == Number && !matches!(self.terms, CalcNode::Product(_)) {
                return Some(self.scale(if div { 1.0 / b } else { b }));
            }
        }
        if !div && self.unit == Number {
            if let Some(a) = self.magnitude() { return Some(rhs.scale(a)); }
        }
        let mut factors = match self.terms {
            CalcNode::Product(v) => v,
            n => vec![(n, false)],
        };
        factors.push((rhs.terms, div));
        Some(Self { unit, terms: CalcNode::Product(factors) })
    }

    fn finish(self) -> Option<CalcVal> {
        match self.terms {
            CalcNode::Value { px: val, percent: pct } => Some(CalcVal::Lin { val, pct, unit: self.unit }),
            n if matches!(self.unit, CalcUnit::Length | CalcUnit::Percent | CalcUnit::LengthPercent) => Some(CalcVal::Node(n)),
            _ => None,
        }
    }
}

struct CalcParser<'a> {
    t: &'a [Token],
    pos: usize,
    depth: usize,
    ctx: &'a LengthCtx,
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
            // `+` and `-` need whitespace on both sides (Values 4 §10.1).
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

    /// Parses the comma-separated sums up to the closing parenthesis.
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

    fn parse_value(&mut self) -> Option<Expr> {
        self.skip_ws();
        let tok = self.t.get(self.pos)?;
        self.pos += 1;
        match tok {
            Token::Number { value, .. } => Some(Expr::scalar(*value, CalcUnit::Number)),
            Token::Percentage(v) => Some(Expr::scalar(*v, CalcUnit::Percent)),
            Token::Dimension { value, unit, .. } => {
                if let Some(px) = unit_to_px(*value, unit, self.ctx) {
                    Some(Expr::scalar(px, CalcUnit::Length))
                } else {
                    Some(Expr::scalar(angle_degrees(*value, unit)?, CalcUnit::Angle))
                }
            }
            Token::Ident(name) => Some(Expr::scalar(match name.to_ascii_lowercase().as_str() {
                "pi" => std::f32::consts::PI,
                "e" => std::f32::consts::E,
                "infinity" => f32::INFINITY,
                "-infinity" => f32::NEG_INFINITY,
                "nan" => f32::NAN,
                _ => return None,
            }, CalcUnit::Number)),
            Token::LeftParen | Token::Function(_) if self.depth < MAX_CALC_DEPTH => {
                let name = match tok {
                    Token::Function(s) => s.to_ascii_lowercase(),
                    _ => "calc".to_owned(),
                };
                self.depth += 1;
                self.skip_ws();
                let mut strategy = RoundStrategy::Nearest;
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
                }
                let args = self.parse_args()?;
                self.depth -= 1;
                function(&name, args, strategy)
            }
            _ => None,
        }
    }
}

fn aggregate(name: &str, args: Vec<Expr>) -> Option<Expr> {
    let unit = args.iter().try_fold(args.first()?.unit, |u, a| u.combine(a.unit))?;
    if unit != CalcUnit::LengthPercent && args.iter().all(|a| a.magnitude().is_some()) {
        let vs = args.iter().filter_map(Expr::magnitude);
        let v = match name {
            "hypot" => vs.fold(0.0, hypot),
            _ => vs.reduce(|a, b| extremum(a, b, name == "min"))?,
        };
        return Some(Expr::scalar(v, unit));
    }
    let nodes = args.into_iter().map(|a| a.terms).collect();
    let terms = match name { "min" => CalcNode::Min(nodes), "max" => CalcNode::Max(nodes), _ => CalcNode::Hypot(nodes) };
    Some(Expr { unit, terms })
}

/// Whether `name` is a math function `function` evaluates.
pub(crate) fn is_math_function(name: &str) -> bool {
    const NAMES: &[&str] = &["calc", "-webkit-calc", "-moz-calc", "min", "max", "clamp", "hypot", "abs", "sign", "round", "mod",
        "rem", "sqrt", "pow", "log", "exp", "sin", "cos", "tan", "asin", "acos", "atan", "atan2"];
    NAMES.iter().any(|k| name.eq_ignore_ascii_case(k))
}

fn function(name: &str, mut args: Vec<Expr>, strategy: RoundStrategy) -> Option<Expr> {
    use CalcUnit::*;
    let n = args.len();
    match (name, n) {
        ("calc" | "-webkit-calc" | "-moz-calc", 1) => return args.pop(),
        ("min" | "max" | "hypot", _) => return aggregate(name, args),
        ("clamp", 3) => {
            let hi = args.pop()?;
            let mid = args.pop()?;
            args.push(aggregate("min", vec![mid, hi])?);
            return aggregate("max", args);
        }
        ("abs" | "sign", 1) => {
            let a = args.pop()?;
            let unit = if name == "sign" { Number } else { a.unit };
            if let Some(v) = a.magnitude() {
                return Some(Expr::scalar(if name == "sign" { sign(v) } else { v.abs() }, unit));
            }
            let a = Box::new(a.terms);
            let terms = if name == "sign" { CalcNode::Sign(a) } else { CalcNode::Abs(a) };
            return Some(Expr { unit, terms });
        }
        ("round" | "mod" | "rem", 2) | ("round", 1) => {
            let b = if n == 2 { args.pop()? } else { Expr::scalar(1.0, Number) };
            let a = args.pop()?;
            if name == "round" && a.unit != b.unit { return None; }
            let unit = a.unit.combine(b.unit)?;
            if a.unit == b.unit {
                if let (Some(x), Some(y)) = (a.magnitude(), b.magnitude()) {
                    let v = match name {
                        "round" => strategy.apply(x, y),
                        "mod" => modulo(x, y),
                        _ => x % y,
                    };
                    return Some(Expr::scalar(v, unit));
                }
            }
            let (x, y) = (Box::new(a.terms), Box::new(b.terms));
            let terms = match name {
                "round" => CalcNode::Round(strategy, x, y),
                "mod" => CalcNode::Mod(x, y),
                _ => CalcNode::Rem(x, y),
            };
            return Some(Expr { unit, terms });
        }
        _ => {}
    }
    let b = match (name, n) {
        (_, 2) => args.pop()?,
        ("log", 1) => Expr::scalar(std::f32::consts::E, Number),
        (_, 1) => Expr::scalar(0.0, Number),
        _ => return None,
    };
    let mut a = args.pop()?;
    let (f, unit) = match (name, n, a.unit, b.unit) {
        ("sqrt", 1, Number, _) => (MathFn::Sqrt, Number),
        ("pow", 2, Number, Number) => (MathFn::Pow, Number),
        ("log", 1 | 2, Number, Number) => (MathFn::Log, Number),
        ("exp", 1, Number, _) => (MathFn::Exp, Number),
        ("sin" | "cos" | "tan", 1, Angle | Number, _) => {
            if a.unit == Angle { a = a.scale(std::f32::consts::PI / 180.0); }
            (match name { "sin" => MathFn::Sin, "cos" => MathFn::Cos, _ => MathFn::Tan }, Number)
        }
        ("asin", 1, Number, _) => (MathFn::Asin, Angle),
        ("acos", 1, Number, _) => (MathFn::Acos, Angle),
        ("atan", 1, Number, _) => (MathFn::Atan, Angle),
        ("atan2", 2, u, v) if u == v => (MathFn::Atan2, Angle),
        _ => return None,
    };
    if let (Some(x), Some(y)) = (a.magnitude(), b.magnitude()) {
        return Some(Expr::scalar(f.eval(x, y), unit));
    }
    Some(Expr { unit, terms: CalcNode::Math(f, Box::new(a.terms), Box::new(b.terms)) })
}

/// Evaluates a component that is one math function.
pub(crate) fn parse_calc(c: &[Token], ctx: &LengthCtx) -> Option<CalcVal> {
    if !matches!(c.first(), Some(Token::Function(_))) {
        return None;
    }
    let mut p = CalcParser { t: c, pos: 0, depth: 0, ctx };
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
            CalcVal::Lin { unit: CalcUnit::LengthPercent, val, pct } =>
                Some(LengthPercentage::Calc(Arc::new(CalcNode::Value { px: val, percent: pct }))),
            CalcVal::Lin { .. } => None,
            CalcVal::Node(n) => Some(LengthPercentage::Calc(Arc::new(n))),
        },
        _ => None,
    }
}

/// A length without a percentage part, in pixels.
pub(crate) fn parse_length(c: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match parse_length_percentage(c, ctx)? {
        LengthPercentage::Px(v) => Some(v),
        _ => None,
    }
}

pub(crate) fn parse_number(c: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match c {
        [Token::Number { value, .. }] => Some(*value),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { val, unit: CalcUnit::Number, .. } => Some(val),
            _ => None,
        },
        _ => None,
    }
}

fn angle_degrees(value: f32, unit: &str) -> Option<f32> {
    match unit.to_ascii_lowercase().as_str() {
        "deg" => Some(value),
        "rad" => Some(value.to_degrees()),
        "grad" => Some(value * 0.9),
        "turn" => Some(value * 360.0),
        _ => None,
    }
}

/// An angle in degrees.
pub(crate) fn parse_angle(c: &[Token]) -> Option<f32> {
    match c {
        [Token::Dimension { value, unit, .. }] => angle_degrees(*value, unit),
        [Token::Number { value, .. }] if *value == 0.0 => Some(0.0),
        [Token::Function(_), ..] => match parse_calc(c, &LengthCtx::default())? {
            CalcVal::Lin { unit: CalcUnit::Angle, val, .. } => Some(val),
            _ => None,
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
        ] {
            let got = parse_number(&tokenize(css), &ctx);
            assert!(got.is_some_and(|v| (v - expected).abs() < 1e-5), "{css}: {got:?}");
        }
        for (css, expected) in [
            ("atan2(1, 1)", 45.0), ("atan2(1px, -1px)", 135.0), ("asin(1)", 90.0),
            ("acos(1)", 0.0), ("atan(1)", 45.0), ("calc(45deg * 2)", 90.0),
            ("clamp(0turn, max(30deg, 50grad), 1turn)", 45.0),
        ] {
            assert_eq!(parse_angle(&tokenize(css)), Some(expected), "{css}");
        }
        for (css, expected) in [("round(up, 7px, 5px)", 10.0), ("hypot(3px, 4px)", 5.0), ("abs(-3px)", 3.0)] {
            assert_eq!(parse_length(&tokenize(css), &ctx), Some(expected), "{css}");
        }
        assert!(crate::validate_declaration("transform", "rotate(calc(45deg * 2)) skewX(atan2(1, 1))").is_some());
        assert!(crate::validate_declaration("background-image", "linear-gradient(calc(45deg + 45deg), red, blue)").is_some());
        assert_eq!(parse_number(&tokenize("calc(-INFINITY)"), &ctx), Some(f32::NEG_INFINITY));
        assert!(parse_number(&tokenize("min(nan, infinity)"), &ctx).unwrap().is_nan());
        for css in ["calc(1px + 1)", "calc(1px * 1px)", "calc(1px / 0px)", "calc(1deg + 0px)",
            "pow(1px, 2)", "sin(10%)", "sqrt(1, 2)", "round(1px)", "round(1px, 2%)", "atan2(1px, 1deg)"] {
            assert!(parse_calc(&tokenize(css), &ctx).is_none(), "{css}");
        }
    }

    #[test]
    fn math_with_layout_percentages_and_nesting() {
        let ctx = LengthCtx::default();
        for (css, small, large) in [
            ("abs(25% - 5px)", 2.5, 5.0), ("calc(3px * sign(25% - 5px))", -3.0, 3.0),
            ("mod(25% - 5px, 4px)", 1.5, 1.0), ("rem(25% - 5px, 4px)", -2.5, 1.0),
            ("round(25% - 1px, 5% + 1px)", 1.5, 9.0), ("calc(50% * sign(25% - 5px))", -5.0, 20.0),
        ] {
            let lp = parse_length_percentage(&tokenize(css), &ctx).unwrap();
            assert!(lp.has_percent(), "{css}");
            assert_eq!((lp.resolve(10.0), lp.resolve(40.0)), (small, large), "{css}");
        }
        for n in [MAX_CALC_DEPTH, MAX_CALC_DEPTH + 1] {
            let css = format!("{}1{}", "calc(".repeat(n), ")".repeat(n));
            assert_eq!(parse_number(&tokenize(&css), &ctx).is_some(), n == MAX_CALC_DEPTH);
        }
    }
}
