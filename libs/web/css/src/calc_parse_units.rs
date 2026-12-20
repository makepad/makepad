#![forbid(unsafe_code)]

//! Typed leaf parsers over CSS Values 4 math: `<length-percentage>`,
//! `<length>`, `<number>`, `<integer>`, `<angle>`, `<resolution>`, `<time>`
//! and `<flex>`, each accepting a plain dimension or a math function.

use crate::calc::{clean_f64, parse_calc, CalcNode, CalcUnit, CalcVal};
use crate::tokenizer::Token;
use crate::values::{unit_to_px, LengthCtx, LengthPercentage};
use std::sync::Arc;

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
            CalcVal::Lin { unit: CalcUnit::LengthPercent, val, pct: 0.0, .. } =>
                Some(LengthPercentage::Calc(Arc::new(CalcNode::WithZeroPercent(val)))),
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
        [token] => token.number(),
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
        [token] => token.number(),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { val, unit: CalcUnit::Number, .. } => Some(val),
            CalcVal::Node(n, CalcUnit::Number, _) => Some(n.resolve(pct_base)),
            _ => None,
        },
        _ => None,
    }
}

/// An independent `<percentage>` has a fixed basis of 100 percentage
/// points, unlike a length-percentage awaiting layout.
pub(crate) fn parse_percentage(c: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match c {
        [Token::Percentage(p)] => Some(*p),
        [Token::Function(_), ..] => match parse_calc(c, ctx)? {
            CalcVal::Lin { pct, unit: CalcUnit::Percent, .. } => Some(pct),
            CalcVal::Node(n, CalcUnit::Percent, _) => Some(n.resolve(100.0)),
            _ => None,
        },
        _ => None,
    }
}

/// `<number> | <percentage>` (as a 0..1-based number; e.g. `50%` -> `0.5`).
pub(crate) fn parse_number_or_percentage(c: &[Token], ctx: &LengthCtx) -> Option<f32> {
    match c {
        [Token::Percentage(p)] => Some(*p / 100.0),
        [token] => token.number(),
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
        [Token::Integer { value, .. }] => Some(*value),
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
    match crate::values::lowercase(unit).as_ref() {
        "deg" => Some(value), "rad" => Some(value.to_degrees()), "grad" => Some(value * 0.9), "turn" => Some(value * 360.0), _ => None,
    }
}
pub(crate) fn time_seconds_f64(value: f64, unit: &str) -> Option<f64> {
    match crate::values::lowercase(unit).as_ref() { "s" => Some(value), "ms" => Some(value / 1000.0), _ => None }
}
pub(crate) fn resolution_dppx_f64(value: f64, unit: &str) -> Option<f64> {
    match crate::values::lowercase(unit).as_ref() {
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
