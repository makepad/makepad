//! Numeric evaluators, AST (`CalcNode`) and CSS Values 4 §10.7 type algebra for
//! `calc()` and math functions.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundStrategy { Nearest, Up, Down, ToZero }

impl RoundStrategy {
    pub(crate) fn apply_f64(self, a: f64, step: f64) -> f64 {
        let b = step.abs();
        if b == 0.0 || b.is_nan() || a.is_nan() || (a.is_infinite() && b.is_infinite()) {
            return f64::NAN;
        }
        if b.is_infinite() && a.is_finite() {
            return match self {
                Self::Up if a > 0.0 => f64::INFINITY,
                Self::Down if a < 0.0 => f64::NEG_INFINITY,
                _ => 0.0f64.copysign(a),
            };
        }
        if a.is_infinite() || a % b == 0.0 {
            return a;
        }
        let q = a / b;
        let n = match self {
            Self::Nearest => if q - q.floor() < 0.5 { q.floor() } else { q.ceil() },
            Self::Up => q.ceil(),
            Self::Down => q.floor(),
            Self::ToZero => q.trunc(),
        };
        n * b
    }
}

pub(crate) fn modulo_f64(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() || b == 0.0 || a.is_infinite() {
        return f64::NAN;
    }
    if b.is_infinite() {
        return if a.is_sign_negative() != b.is_sign_negative() { f64::NAN } else { a };
    }
    let r = a % b;
    if r == 0.0 {
        0.0f64.copysign(b)
    } else if r.is_sign_negative() != b.is_sign_negative() {
        r + b
    } else {
        r
    }
}

pub(crate) fn sign_f64(v: f64) -> f64 {
    if v.is_nan() || v == 0.0 { v } else { v.signum() }
}

/// Exact CSS Values 4 trig evaluation for radians (`rad`), handling special multiples of pi/2.
pub(crate) fn trig_eval_rad(kind: MathFn, rad: f64) -> f64 {
    if !rad.is_finite() {
        return f64::NAN;
    }
    let deg = rad.to_degrees();
    let k = (deg / 90.0).round();
    if (deg - k * 90.0).abs() < 1e-11 {
        let q = (k as i64).rem_euclid(4);
        return match (kind, q) {
            (MathFn::Sin, 0) => 0.0f64.copysign(rad),
            (MathFn::Sin, 1) => 1.0,
            (MathFn::Sin, 2) => 0.0,
            (MathFn::Sin, 3) => -1.0,
            (MathFn::Cos, 0) => 1.0,
            (MathFn::Cos, 1 | 3) => 0.0,
            (MathFn::Cos, 2) => -1.0,
            (MathFn::Tan, 0 | 2) => 0.0f64.copysign(rad),
            (MathFn::Tan, 1) => f64::INFINITY,
            (MathFn::Tan, 3) => f64::NEG_INFINITY,
            _ => f64::NAN,
        };
    }
    match kind {
        MathFn::Sin => rad.sin(),
        MathFn::Cos => rad.cos(),
        MathFn::Tan => {
            if ((deg - 45.0) / 180.0 - ((deg - 45.0) / 180.0).round()).abs() < 1e-12 {
                1.0
            } else if ((deg + 45.0) / 180.0 - ((deg + 45.0) / 180.0).round()).abs() < 1e-12 {
                -1.0
            } else {
                rad.tan()
            }
        }
        _ => f64::NAN,
    }
}

/// The scalar functions, their CSS names and accepted argument counts.
macro_rules! math_functions {
    ($($variant:ident => $name:literal : $arity:pat,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum MathFn { $($variant,)* }

        impl MathFn {
            pub(crate) const NAMES: &'static [&'static str] = &[$($name,)*];

            pub(crate) fn prefix(self) -> &'static str {
                match self { $(Self::$variant => concat!($name, "("),)* }
            }

            pub(crate) fn parse(name: &str, count: usize) -> Option<Self> {
                match (name, count) {
                    $(($name, $arity) => Some(Self::$variant),)*
                    _ => None,
                }
            }
        }
    };
}

math_functions! {
    Sqrt => "sqrt": 1,
    Pow => "pow": 2,
    Log => "log": 1 | 2,
    Exp => "exp": 1,
    Sin => "sin": 1,
    Cos => "cos": 1,
    Tan => "tan": 1,
    Asin => "asin": 1,
    Acos => "acos": 1,
    Atan => "atan": 1,
    Atan2 => "atan2": 2,
}

impl MathFn {
    pub(crate) fn default_rhs(self) -> f64 {
        if self == Self::Log { std::f64::consts::E } else { 0.0 }
    }

    pub(crate) fn eval_f64(self, a: f64, b: f64) -> f64 {
        if a.is_nan() || b.is_nan() { return f64::NAN; }
        match self {
            Self::Sqrt => a.sqrt(),
            Self::Pow if a.abs() == 1.0 && b.is_infinite() => f64::NAN,
            Self::Pow => a.powf(b),
            Self::Log if b == 1.0 || b <= 0.0 || a < 0.0 => f64::NAN,
            // CSS Values 4 §10.4: log_b(1) is always +0 (never -0 when 0 < b < 1).
            Self::Log if a == 1.0 => 0.0,
            Self::Log => a.ln() / b.ln(),
            Self::Exp => a.exp(),
            Self::Sin | Self::Cos | Self::Tan => trig_eval_rad(self, a),
            Self::Asin => a.asin().to_degrees(),
            Self::Acos => a.acos().to_degrees(),
            Self::Atan => a.atan().to_degrees(),
            Self::Atan2 => a.atan2(b).to_degrees(),
        }
    }
}

pub(crate) fn extremum_f64(a: f64, b: f64, min: bool) -> f64 {
    if a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    // CSS orders -0 below +0; `f64::min`/`max` leave the sign of a zero tie unspecified.
    if min == a.total_cmp(&b).is_le() { a } else { b }
}

pub(crate) fn hypot_f64(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() { f64::NAN } else { a.hypot(b) }
}

pub(crate) fn progress_f64(val: f64, from: f64, to: f64, clamp: bool) -> f64 {
    if val.is_nan() || from.is_nan() || to.is_nan() {
        return f64::NAN;
    }
    if from == to && (clamp || val == from) {
        return 0.0;
    }
    let r = (val - from) / (to - from);
    if r.is_nan() {
        return f64::NAN;
    }
    if clamp { r.clamp(0.0, 1.0) } else { r }
}

/// Relative units are already pixels. Only the percentage base is still open.
#[derive(Clone, Debug, PartialEq)]
pub enum CalcNode {
    /// The used basis in the second argument of calc-size().
    Size,
    Value { px: f32, percent: f32 },
    /// A mixed length whose percentage terms cancel. Still indefinite
    /// without a percentage basis, unlike a pure length in calc-size().
    WithZeroPercent(f32),
    Sum(Vec<CalcNode>),
    Scale(Box<CalcNode>, f32),
    Min(Vec<CalcNode>),
    Max(Vec<CalcNode>),
    Hypot(Vec<CalcNode>),
    /// The draw is fixed when computing style. Bounds and step still
    /// depend on the used percentage basis, which can even be negative.
    Random { fixed: f64, bounds: Box<(CalcNode, CalcNode, Option<CalcNode>)> },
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
        self.resolve_f64(f64::from(base)) as f32
    }

    pub(crate) fn resolve_f64(&self, base: f64) -> f64 {
        self.resolve_with_size(base, 0.0)
    }

    pub(crate) fn resolve_with_size(&self, base: f64, size: f64) -> f64 {
        let eval = |n: &Self| n.resolve_with_size(base, size);
        match self {
            Self::Size => size,
            Self::WithZeroPercent(px) => f64::from(*px),
            Self::Value { px, percent } => f64::from(*px) + base * f64::from(*percent) / 100.0,
            Self::Sum(v) => v.iter().map(|n| eval(n)).sum(),
            Self::Scale(n, k) => eval(n) * f64::from(*k),
            Self::Min(v) => v.iter().fold(f64::INFINITY, |s, n| extremum_f64(s, eval(n), true)),
            Self::Max(v) => v.iter().fold(f64::NEG_INFINITY, |s, n| extremum_f64(s, eval(n), false)),
            Self::Hypot(v) => v.iter().fold(0.0, |h, n| hypot_f64(h, eval(n))),
            Self::Random { fixed, bounds } => crate::random_fn::random_value(
                eval(&bounds.0), eval(&bounds.1), bounds.2.as_ref().map(eval), *fixed,
            ),
            Self::Abs(n) => eval(n).abs(),
            Self::Sign(n) => sign_f64(eval(n)),
            Self::Mod(a, b) => modulo_f64(eval(a), eval(b)),
            Self::Rem(a, b) => eval(a) % eval(b),
            Self::Round(s, a, b) => s.apply_f64(eval(a), eval(b)),
            Self::Math(f, a, b) => f.eval_f64(eval(a), eval(b)),
            Self::Product(v) => v.iter().fold(1.0, |s, (n, div)| {
                if *div { s / eval(n) } else { s * eval(n) }
            }),
        }
    }

    pub fn has_percent(&self) -> bool {
        match self {
            Self::Size => false,
            Self::WithZeroPercent(_) => true,
            Self::Value { percent, .. } => *percent != 0.0,
            Self::Sum(v) | Self::Min(v) | Self::Max(v) | Self::Hypot(v) => v.iter().any(Self::has_percent),
            Self::Random { bounds, .. } => bounds.0.has_percent() || bounds.1.has_percent()
                || bounds.2.as_ref().is_some_and(Self::has_percent),
            Self::Scale(n, _) | Self::Abs(n) | Self::Sign(n) => n.has_percent(),
            Self::Mod(a, b) | Self::Rem(a, b) | Self::Round(_, a, b) | Self::Math(_, a, b) =>
                a.has_percent() || b.has_percent(),
            Self::Product(v) => v.iter().any(|(n, _)| n.has_percent()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CalcUnit { Number, Length, Percent, LengthPercent, Angle, AnglePercent, Time, Resolution, Flex }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PctHint { Length, Angle }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct CalcType {
    pub(crate) len: i8,
    pub(crate) angle: i8,
    pub(crate) time: i8,
    pub(crate) res: i8,
    pub(crate) flex: i8,
    /// Power of pure unhinted percentage (`10%` has `pct: 1`).
    pub(crate) pct: i8,
    /// Base dimension unified with `%` (CSS Values 4 §10.7 percent hint).
    pub(crate) pct_hint: Option<PctHint>,
    /// True if a percentage appeared anywhere in the expression (even inside `sign(50%)`).
    pub(crate) pct_used: bool,
}

impl CalcType {
    pub(crate) const NUMBER: Self = Self { len: 0, angle: 0, time: 0, res: 0, flex: 0, pct: 0, pct_hint: None, pct_used: false };
    pub(crate) const LENGTH: Self = Self { len: 1, ..Self::NUMBER };
    pub(crate) const ANGLE: Self = Self { angle: 1, ..Self::NUMBER };
    pub(crate) const TIME: Self = Self { time: 1, ..Self::NUMBER };
    pub(crate) const RESOLUTION: Self = Self { res: 1, ..Self::NUMBER };
    pub(crate) const FLEX: Self = Self { flex: 1, ..Self::NUMBER };
    pub(crate) const PERCENT: Self = Self { pct: 1, pct_used: true, ..Self::NUMBER };

    pub(crate) fn is_number(self) -> bool {
        self.len == 0 && self.angle == 0 && self.time == 0 && self.res == 0 && self.flex == 0 && self.pct == 0
    }

    pub(crate) fn is_angle(self) -> bool {
        self.len == 0 && self.angle == 1 && self.time == 0 && self.res == 0 && self.flex == 0 && self.pct == 0
    }

    pub(crate) fn is_pure_percent(self) -> bool {
        self.len == 0 && self.angle == 0 && self.time == 0 && self.res == 0 && self.flex == 0 && self.pct == 1 && self.pct_hint.is_none()
    }

    pub(crate) fn dims(self) -> (i8, i8, i8, i8, i8) {
        (self.len, self.angle, self.time, self.res, self.flex)
    }

    fn apply_hint(mut self, hint: PctHint) -> Option<Self> {
        if self.pct != 0 {
            match hint {
                PctHint::Length => self.len = self.len.checked_add(self.pct)?,
                PctHint::Angle => self.angle = self.angle.checked_add(self.pct)?,
            }
            self.pct = 0;
        }
        self.pct_hint = Some(hint);
        Some(self)
    }

    fn infer_hint(a: Self, b: Self) -> Option<Option<PctHint>> {
        if let (Some(ha), Some(hb)) = (a.pct_hint, b.pct_hint) {
            return (ha == hb).then_some(Some(ha));
        }
        if let Some(h) = a.pct_hint.or(b.pct_hint) {
            return Some(Some(h));
        }
        let dim_hint = |d: Self| -> Option<PctHint> {
            if d.len != 0 && d.angle == 0 && d.time == 0 && d.res == 0 && d.flex == 0 {
                Some(PctHint::Length)
            } else if d.angle != 0 && d.len == 0 && d.time == 0 && d.res == 0 && d.flex == 0 {
                Some(PctHint::Angle)
            } else {
                None
            }
        };
        if a.pct != 0 && b.pct == 0 {
            return Some(dim_hint(b));
        }
        if b.pct != 0 && a.pct == 0 {
            return Some(dim_hint(a));
        }
        Some(None)
    }

    pub(crate) fn combine(self, rhs: Self) -> Option<Self> {
        let pct_used = self.pct_used || rhs.pct_used;
        let hint = Self::infer_hint(self, rhs)?;
        let (a, b) = match hint {
            Some(h) => (self.apply_hint(h)?, rhs.apply_hint(h)?),
            None => (self, rhs),
        };
        if a.dims() == b.dims() && a.pct == b.pct {
            Some(Self { pct_hint: hint, pct_used, ..a })
        } else {
            None
        }
    }

    pub(crate) fn product(self, rhs: Self, div: bool) -> Option<Self> {
        let pct_used = self.pct_used || rhs.pct_used;
        let hint = Self::infer_hint(self, rhs)?;
        let (a, b) = match hint {
            Some(h) => (self.apply_hint(h)?, rhs.apply_hint(h)?),
            None => (self, rhs),
        };
        let s: i8 = if div { -1 } else { 1 };
        let len = a.len.checked_add(b.len.checked_mul(s)?)?;
        let angle = a.angle.checked_add(b.angle.checked_mul(s)?)?;
        let time = a.time.checked_add(b.time.checked_mul(s)?)?;
        let res = a.res.checked_add(b.res.checked_mul(s)?)?;
        let flex = a.flex.checked_add(b.flex.checked_mul(s)?)?;
        let pct = a.pct.checked_add(b.pct.checked_mul(s)?)?;
        Some(Self { len, angle, time, res, flex, pct, pct_hint: hint, pct_used })
    }

    pub(crate) fn to_unit(self) -> Option<CalcUnit> {
        use CalcUnit::*;
        match (self.len, self.angle, self.time, self.res, self.flex, self.pct, self.pct_hint) {
            (0, 0, 0, 0, 0, 0, _) => Some(Number),
            (1, 0, 0, 0, 0, 0, None) => Some(Length),
            (1, 0, 0, 0, 0, 0, Some(PctHint::Length)) => Some(LengthPercent),
            (0, 0, 0, 0, 0, 1, None) => Some(Percent),
            (0, 1, 0, 0, 0, 0, None) => Some(Angle),
            (0, 1, 0, 0, 0, 0, Some(PctHint::Angle)) => Some(AnglePercent),
            (0, 0, 1, 0, 0, 0, None) => Some(Time),
            (0, 0, 0, 1, 0, 0, None) => Some(Resolution),
            (0, 0, 0, 0, 1, 0, None) => Some(Flex),
            _ => None,
        }
    }
}
