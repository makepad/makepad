#![forbid(unsafe_code)]
//! CSS Values 4/5 specified-value calculation tree simplification and canonical
//! serialization (`calc()`, `min()`, `max()`, `clamp()`, trig/exp/step/sign/progress).

use crate::calc::{angle_degrees_f64, is_math_function, resolution_dppx_f64, time_seconds_f64, RoundStrategy};
pub(crate) use crate::calc_simplify::Parser;
use crate::calc_simplify::simplify_sum;

#[path = "calc_size_ser.rs"]
mod calc_size_ser;
pub(crate) use calc_size_ser::{
    calc_size_css, canonicalize_math_in_tokens, canonicalize_math_in_tokens_with_idents, serialize_math_fn,
    weighted_size_sum,
};

pub(crate) const MAX_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum UnitKey {
    Num,
    Pct,
    Dim(String),
}

impl UnitKey {
    pub(crate) fn is_absolute(&self) -> bool {
        matches!(self, Self::Num)
            || matches!(self, Self::Dim(u) if matches!(u.as_str(), "px" | "deg" | "s" | "dppx"))
    }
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
    Min(Vec<SpecNode>),
    Max(Vec<SpecNode>),
    Clamp(Option<Box<SpecNode>>, Box<SpecNode>, Option<Box<SpecNode>>),
    Round(RoundStrategy, Box<SpecNode>, Option<Box<SpecNode>>),
    Mod(Box<SpecNode>, Box<SpecNode>),
    Rem(Box<SpecNode>, Box<SpecNode>),
    Hypot(Vec<SpecNode>),
    Abs(Box<SpecNode>),
    Sign(Box<SpecNode>),
    Progress(bool, Box<SpecNode>, Box<SpecNode>, Box<SpecNode>),
    Math1(&'static str, Box<SpecNode>),
    Math2(&'static str, Box<SpecNode>, Box<SpecNode>),
    SiblingIndex,
    SiblingCount,
    /// `random(<key>, min, max, step?)`; the key is its canonical text, `""` when omitted.
    Random(String, Vec<SpecNode>),
    /// `calc-mix(<value> <weight>?#)`, kept when a value or weight resolves later.
    CalcMix(Vec<(SpecNode, Option<SpecNode>)>),
    Ident(String),
}

impl SpecNode {
    pub(crate) fn as_scalar(&self) -> Option<(f64, UnitKey)> {
        match self {
            Self::Num(v) => Some((*v, UnitKey::Num)),
            Self::Pct(v) => Some((*v, UnitKey::Pct)),
            Self::Dim(v, u) => Some((*v, UnitKey::Dim(u.clone()))),
            _ => None,
        }
    }

    pub(crate) fn from_scalar(v: f64, u: UnitKey) -> Self {
        match u {
            UnitKey::Num => Self::Num(v),
            UnitKey::Pct => Self::Pct(v),
            UnitKey::Dim(s) => Self::Dim(v, s),
        }
    }

    /// Whether a root node serializes as its own function rather than inside `calc()`.
    /// An unresolved `pow()`, `sqrt()`, `exp()`, `log()` or trigonometric function keeps
    /// its `calc()` wrapper.
    pub(crate) fn is_math_fn_root(&self) -> bool {
        matches!(
            self,
            Self::Min(_)
                | Self::Max(_)
                | Self::Clamp(..)
                | Self::Round(..)
                | Self::Mod(..)
                | Self::Rem(..)
                | Self::Hypot(_)
                | Self::Abs(_)
                | Self::Sign(_)
                | Self::Progress(..)
                | Self::SiblingIndex
                | Self::SiblingCount
                | Self::Random(..)
                | Self::CalcMix(_)
        )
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
    let u = unit.to_ascii_lowercase();
    if let Some(px) = match u.as_str() {
        "px" => Some(value),
        "in" => Some(value * 96.0),
        "cm" => Some(value * 96.0 / 2.54),
        "mm" => Some(value * 96.0 / 25.4),
        "q" => Some(value * 96.0 / 101.6),
        "pt" => Some(value * 96.0 / 72.0),
        "pc" => Some(value * 16.0),
        _ => None,
    } {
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
    if u == "fr" {
        return Some((value, "fr".to_owned()));
    }
    const REL: &[&str] = &[
        "em", "ex", "cap", "ch", "ic", "rem", "rex", "rcap", "rch", "ric", "lh", "rlh",
        "vw", "vh", "vi", "vb", "vmin", "vmax",
        "svw", "svh", "svi", "svb", "svmin", "svmax",
        "lvw", "lvh", "lvi", "lvb", "lvmin", "lvmax",
        "dvw", "dvh", "dvi", "dvb", "dvmin", "dvmax",
        "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax",
    ];
    REL.contains(&u.as_str()).then_some((value, u))
}

pub(crate) fn fmt_num(v: f64) -> String {
    if v.is_nan() {
        return "NaN".to_owned();
    }
    if v == f64::INFINITY {
        return "infinity".to_owned();
    }
    if v == f64::NEG_INFINITY {
        return "-infinity".to_owned();
    }
    if v == 0.0 {
        return "0".to_owned();
    }
    let abs = v.abs();
    if abs >= 1e-6 && abs < 1e6 {
        let exp = abs.log10().floor() as i32;
        let factor = 10f64.powi(5 - exp);
        let rounded = (v * factor).round() / factor;
        let r = rounded as f32;
        return if r == 0.0 { "0".to_owned() } else { format!("{r}") };
    }
    let vf = v as f32;
    if vf.is_finite() && (abs >= 1e-6 && abs <= 1e15) {
        if vf == 0.0 { "0".to_owned() } else { format!("{vf}") }
    } else {
        format!("{v}")
    }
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
        SpecNode::Min(args) | SpecNode::Max(args) | SpecNode::Hypot(args) => {
            out.push_str(match node { SpecNode::Min(_) => "min(", SpecNode::Max(_) => "max(", _ => "hypot(" });
            for (i, a) in args.iter().enumerate() {
                if i > 0 { out.push_str(", "); }
                fmt_node(a, out, false, false);
            }
            out.push(')');
        }
        SpecNode::Clamp(lo, mid, hi) => {
            out.push_str("clamp(");
            match lo { Some(n) => fmt_node(n, out, false, false), None => out.push_str("none") }
            out.push_str(", ");
            fmt_node(mid, out, false, false);
            out.push_str(", ");
            match hi { Some(n) => fmt_node(n, out, false, false), None => out.push_str("none") }
            out.push(')');
        }
        SpecNode::Round(strategy, a, b) => {
            out.push_str("round(");
            match strategy {
                RoundStrategy::Nearest => {}
                RoundStrategy::Up => out.push_str("up, "),
                RoundStrategy::Down => out.push_str("down, "),
                RoundStrategy::ToZero => out.push_str("to-zero, "),
            }
            fmt_node(a, out, false, false);
            if let Some(step) = b {
                out.push_str(", ");
                fmt_node(step, out, false, false);
            }
            out.push(')');
        }
        SpecNode::Mod(a, b) | SpecNode::Rem(a, b) => {
            out.push_str(if matches!(node, SpecNode::Mod(..)) { "mod(" } else { "rem(" });
            fmt_node(a, out, false, false);
            out.push_str(", ");
            fmt_node(b, out, false, false);
            out.push(')');
        }
        SpecNode::Abs(a) | SpecNode::Sign(a) => {
            out.push_str(if matches!(node, SpecNode::Abs(_)) { "abs(" } else { "sign(" });
            fmt_node(a, out, false, false);
            out.push(')');
        }
        SpecNode::Progress(clamp, v, f, t) => {
            out.push_str(if *clamp { "progress(" } else { "progress(no-clamp " });
            fmt_node(v, out, false, false);
            out.push_str(", ");
            fmt_node(f, out, false, false);
            out.push_str(", ");
            fmt_node(t, out, false, false);
            out.push(')');
        }
        SpecNode::Math1(name, a) => {
            out.push_str(name);
            out.push('(');
            fmt_node(a, out, false, false);
            out.push(')');
        }
        SpecNode::Math2(name, a, b) => {
            out.push_str(name);
            out.push('(');
            fmt_node(a, out, false, false);
            out.push_str(", ");
            fmt_node(b, out, false, false);
            out.push(')');
        }
        SpecNode::Random(key, args) => {
            out.push_str("random(");
            if !key.is_empty() {
                out.push_str(key);
                out.push_str(", ");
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
        SpecNode::SiblingIndex => out.push_str("sibling-index()"),
        SpecNode::SiblingCount => out.push_str("sibling-count()"),
        SpecNode::Ident(s) => out.push_str(s),
    }
}
