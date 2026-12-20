#![forbid(unsafe_code)]
//! CSS Values 4/5 specified-value calculation tree simplification and canonical
//! serialization (`calc()`, `min()`, `max()`, `clamp()`, trig/exp/step/sign/progress).

use crate::calc::{angle_degrees_f64, is_math_function, resolution_dppx_f64, time_seconds_f64, MathFn, RoundStrategy};
pub(crate) use crate::calc_simplify::Parser;
use crate::calc_simplify::simplify_sum;

#[path = "calc_size_ser.rs"]
mod calc_size_ser;
pub(crate) use calc_size_ser::{
    calc_size_css, canonicalize_math_in_tokens, canonicalize_math_in_tokens_with_idents, serialize_math_fn,
    weighted_size_sum,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum UnitKey<'a> {
    Num,
    Pct,
    Dim(&'a str),
}

impl UnitKey<'_> {
    pub(crate) fn is_absolute(self) -> bool {
        matches!(self, Self::Num | Self::Dim("px" | "deg" | "s" | "dppx"))
    }
}

/// An unresolved function retains the argument vector the parser already built.
#[derive(Clone, Debug)]
pub(crate) enum Call {
    Min,
    Max,
    Clamp,
    Round(RoundStrategy),
    Mod,
    Rem,
    Hypot,
    Abs,
    Sign,
    Progress(bool),
    Scalar(MathFn),
    /// Canonical sharing key, empty when omitted.
    Random(String),
}

#[derive(Clone, Debug)]
pub(crate) enum SpecNode {
    Num(f64),
    Pct(f64),
    Dim(f64, String),
    Sum(Vec<SpecNode>),
    Product(Vec<SpecNode>),
    Neg(Box<SpecNode>),
    Invert(Box<SpecNode>),
    Call(Call, Vec<SpecNode>),
    SiblingIndex,
    RangeIndex,
    SiblingCount,
    /// `calc-mix(<value> <weight>?#)`, kept when a value or weight resolves later.
    CalcMix(Vec<(SpecNode, Option<SpecNode>)>),
    Ident(String),
    /// A valid `anchor()` or `anchor-size()` call, as its canonical text.
    Anchor(String),
}

impl SpecNode {
    pub(crate) fn as_scalar(&self) -> Option<(f64, UnitKey<'_>)> {
        match self {
            Self::Num(v) => Some((*v, UnitKey::Num)),
            Self::Pct(v) => Some((*v, UnitKey::Pct)),
            Self::Dim(v, u) => Some((*v, UnitKey::Dim(u))),
            _ => None,
        }
    }

    pub(crate) fn scalar_in(&self, unit: UnitKey<'_>) -> Option<f64> {
        let (value, actual) = self.as_scalar()?;
        (actual == unit).then_some(value)
    }

    pub(crate) fn from_scalar(v: f64, u: UnitKey<'_>) -> Self {
        match u {
            UnitKey::Num => Self::Num(v),
            UnitKey::Pct => Self::Pct(v),
            UnitKey::Dim(s) => Self::Dim(v, s.to_owned()),
        }
    }

    /// Whether a root node serializes as its own function rather than inside `calc()`.
    /// An unresolved `pow()`, `sqrt()`, `exp()`, `log()` or trigonometric function keeps
    /// its `calc()` wrapper.
    pub(crate) fn is_math_fn_root(&self) -> bool {
        match self {
            Self::Call(call, _) => !matches!(call, Call::Scalar(_)),
            Self::SiblingIndex | Self::RangeIndex | Self::SiblingCount | Self::CalcMix(_) | Self::Anchor(_) => true,
            _ => false,
        }
    }

    pub(crate) fn sort_key(&self) -> (u8, &str) {
        match self {
            Self::Num(_) => (0, ""),
            Self::Pct(_) => (1, ""),
            Self::Dim(_, u) => (2, u.as_str()),
            _ => (3, ""), // Non-numeric terms retain their relative order.
        }
    }

    pub(crate) fn scale_finite(self, k: f64) -> Self {
        match self {
            Self::Num(v) => Self::Num(v * k),
            Self::Pct(v) => Self::Pct(v * k),
            Self::Dim(v, u) => Self::Dim(v * k, u),
            Self::Sum(terms) => simplify_sum(terms.into_iter().map(|t| t.scale_finite(k)).collect()),
            Self::Neg(inner) => inner.scale_finite(-k),
            other => {
                if k == -1.0 {
                    Self::Neg(Box::new(other))
                } else {
                    Self::Product(vec![Self::Num(k), other])
                }
            }
        }
    }
}

pub(crate) fn canonical_dim(value: f64, unit: &str) -> Option<(f64, String)> {
    let u = crate::values::lowercase(unit);
    if let Some(px) = crate::values::absolute_px(value, &u) {
        return Some((px, "px".to_owned()));
    }
    if let Some(deg) = angle_degrees_f64(value, &u) {
        return Some((deg, "deg".to_owned()));
    }
    if let Some(sec) = time_seconds_f64(value, &u) {
        return Some((sec, "s".to_owned()));
    }
    if let Some(dppx) = resolution_dppx_f64(value, &u) {
        return Some((dppx, "dppx".to_owned()));
    }
    (u == "fr" || crate::values::RelativeUnit::parse(&u).is_some()).then(|| (value, u.into_owned()))
}

pub(crate) fn fmt_num(v: f64) -> String {
    let abs = v.abs();
    if abs >= 1e-6 && abs < 1e6 {
        let exp = abs.log10().floor() as i32;
        let factor = 10f64.powi(5 - exp);
        let rounded = (v * factor).round() / factor;
        return crate::cssom_specified::fmt_f32(rounded as f32);
    }
    crate::cssom_specified::fmt_f64(v)
}

fn fmt_node(node: &SpecNode, out: &mut String, in_sum: bool, in_product: bool) {
    match node {
        SpecNode::Num(v) => out.push_str(&fmt_num(*v)),
        SpecNode::Pct(v) => {
            if !v.is_finite() {
                out.push_str(&fmt_num(*v));
                out.push_str(" * 1%");
            } else {
                out.push_str(&fmt_num(*v));
                out.push('%');
            }
        }
        SpecNode::Dim(v, u) => {
            if !v.is_finite() {
                out.push_str(&fmt_num(*v));
                out.push_str(" * 1");
                out.push_str(u);
            } else {
                out.push_str(&fmt_num(*v));
                out.push_str(u);
            }
        }
        SpecNode::Sum(terms) => {
            if in_product { out.push('('); }
            for (i, t) in terms.iter().enumerate() {
                if i == 0 {
                    fmt_node(t, out, true, false);
                    continue;
                }
                match t {
                    SpecNode::Neg(inner) => {
                        out.push_str(" - ");
                        fmt_node(inner, out, true, false);
                    }
                    SpecNode::Num(v) if v.is_finite() && *v < 0.0 => {
                        out.push_str(" - ");
                        out.push_str(&fmt_num(-*v));
                    }
                    SpecNode::Pct(v) if v.is_finite() && *v < 0.0 => {
                        out.push_str(" - ");
                        out.push_str(&fmt_num(-*v));
                        out.push('%');
                    }
                    SpecNode::Dim(v, u) if v.is_finite() && *v < 0.0 => {
                        out.push_str(" - ");
                        out.push_str(&fmt_num(-*v));
                        out.push_str(u);
                    }
                    other => {
                        out.push_str(" + ");
                        fmt_node(other, out, true, false);
                    }
                }
            }
            if in_product { out.push(')'); }
        }
        SpecNode::Product(factors) => {
            if in_sum { out.push('('); }
            for (i, f) in factors.iter().enumerate() {
                if i == 0 {
                    fmt_node(f, out, false, true);
                } else if let SpecNode::Invert(inner) = f {
                    out.push_str(" / ");
                    fmt_node(inner, out, false, true);
                } else {
                    out.push_str(" * ");
                    fmt_node(f, out, false, true);
                }
            }
            if in_sum { out.push(')'); }
        }
        SpecNode::Neg(inner) => {
            out.push_str("(-1 * ");
            fmt_node(inner, out, false, true);
            out.push(')');
        }
        SpecNode::Invert(inner) => {
            out.push_str("(1 / ");
            fmt_node(inner, out, false, true);
            out.push(')');
        }
        SpecNode::Call(call, args) => {
            out.push_str(match call {
                Call::Min => "min(",
                Call::Max => "max(",
                Call::Hypot => "hypot(",
                Call::Clamp => "clamp(",
                Call::Round(RoundStrategy::Nearest) => "round(",
                Call::Round(RoundStrategy::Up) => "round(up, ",
                Call::Round(RoundStrategy::Down) => "round(down, ",
                Call::Round(RoundStrategy::ToZero) => "round(to-zero, ",
                Call::Mod => "mod(",
                Call::Rem => "rem(",
                Call::Abs => "abs(",
                Call::Sign => "sign(",
                Call::Progress(true) => "progress(",
                Call::Progress(false) => "progress(no-clamp ",
                Call::Scalar(f) => f.prefix(),
                Call::Random(_) => "random(",
            });
            if let Call::Random(key) = call {
                if !key.is_empty() {
                    out.push_str(key);
                    out.push_str(", ");
                }
            }
            for (i, a) in args.iter().enumerate() {
                if i > 0 { out.push_str(", "); }
                fmt_node(a, out, false, false);
            }
            out.push(')');
        }
        SpecNode::CalcMix(items) => {
            out.push_str("calc-mix(");
            for (i, (value, weight)) in items.iter().enumerate() {
                if i > 0 { out.push_str(", "); }
                fmt_node(value, out, false, false);
                match weight {
                    Some(SpecNode::Pct(p)) if (0.0..=100.0).contains(p) => {
                        out.push(' ');
                        fmt_node(&SpecNode::Pct(*p), out, false, false);
                    }
                    Some(w) => {
                        out.push_str(if w.is_math_fn_root() { " " } else { " calc(" });
                        fmt_node(w, out, false, false);
                        if !w.is_math_fn_root() { out.push(')'); }
                    }
                    None => {}
                }
            }
            out.push(')');
        }
        SpecNode::RangeIndex => out.push_str("range-index()"),
        SpecNode::SiblingIndex => out.push_str("sibling-index()"),
        SpecNode::SiblingCount => out.push_str("sibling-count()"),
        SpecNode::Ident(s) | SpecNode::Anchor(s) => out.push_str(s),
    }
}
