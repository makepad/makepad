//! Backwards-compatible unit/length/viewBox helpers delegating to `crate::values`.

pub use crate::values::{parse_duration, parse_points, parse_viewbox, viewbox_transform};
use crate::values::{parse_f32, parse_len, SvgLen};

pub fn parse_length(s: &str) -> Option<f32> {
    match parse_len(s)? {
        SvgLen::Px(v) => Some(v),
        SvgLen::Em(e) => Some(e * 16.0),
        SvgLen::Ex(x) => Some(x * 8.0),
        SvgLen::Rem(r) => Some(r * 16.0),
        SvgLen::Pct(_) | SvgLen::Calc { .. } => None,
    }
}

pub fn parse_length_or_percent(s: &str, reference: f32) -> Option<f32> {
    parse_len(s).map(|l| l.resolve(reference))
}

pub fn parse_number(s: &str) -> Option<f32> {
    parse_f32(s)
}
