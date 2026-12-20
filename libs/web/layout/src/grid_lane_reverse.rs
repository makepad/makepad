#![forbid(unsafe_code)]
//! Grid-lanes flow direction and alignment in logical packing coordinates.
use crate::align_util::{ContentAlign, ContentKw, SelfAlign, SelfKw};
use makepad_web_css::{BoxStyle, GridAutoFlow, PropId};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct LaneFlowDir {
    pub fill_reverse: bool,
    pub track_reverse: bool,
    pub dense: bool,
    pub tolerance_px: f32,
}

pub(super) fn reversed_axes(bs: &BoxStyle, grid_axis: usize) -> [bool; 2] {
    let value = bs.ext.as_ref().and_then(|e| e.extra(PropId::GridLanesDirection)).unwrap_or("");
    let mut reverse = [false; 2];
    for word in value.split_ascii_whitespace() {
        match word {
            "track-reverse" => reverse[grid_axis] = true,
            "fill-reverse" => reverse[1 - grid_axis] = true,
            _ => {}
        }
    }
    reverse
}

pub(crate) fn parse_lane_flow(bs: &BoxStyle, font_size: f32, grid_axis_basis: f32) -> LaneFlowDir {
    let extra = |id| bs.ext.as_ref().and_then(|e| e.extra(id));
    let [track_reverse, fill_reverse] = reversed_axes(bs, 0);
    let length = |word: &str| -> Option<f32> {
        if word.parse::<f32>().ok() == Some(0.0) {
            Some(0.0)
        } else if let Some(em) = word.strip_suffix("em") {
            Some(em.parse::<f32>().ok()? * font_size)
        } else if let Some(px) = word.strip_suffix("px") {
            px.parse().ok()
        } else {
            Some(word.strip_suffix('%')?.parse::<f32>().ok()? * grid_axis_basis * 0.01)
        }
    };
    let tolerance = match extra(PropId::FitTolerance) {
        None | Some("normal") => font_size,
        Some("infinite") => f32::INFINITY,
        Some(value) => length(value).or_else(|| {
            let mut terms = value.strip_prefix("calc(")?.strip_suffix(')')?.split_ascii_whitespace();
            let a = length(terms.next()?)?;
            let sign = terms.next()?;
            let b = length(terms.next()?)?;
            match sign { "+" => Some(a + b), "-" => Some(a - b), _ => None }
        }).unwrap_or(font_size),
    };
    LaneFlowDir {
        track_reverse,
        fill_reverse,
        dense: extra(PropId::GridLanesPack) == Some("dense")
            || matches!(bs.grid.grid_auto_flow, GridAutoFlow::RowDense | GridAutoFlow::ColumnDense),
        tolerance_px: tolerance.max(0.0),
    }
}

/// Flex-relative alignment follows the flow. Logical start/end and physical
/// left/right keep their writing-mode meaning when a packing axis is reversed.
pub(super) fn content(mut a: ContentAlign, reverse: bool) -> ContentAlign {
    if reverse {
        a.kw = match a.kw {
            ContentKw::FlexStart => ContentKw::End,
            ContentKw::FlexEnd => ContentKw::Start,
            other => other,
        };
    }
    a
}

pub(super) fn self_align(mut a: SelfAlign, reverse: bool, stacking_axis: bool) -> SelfAlign {
    if reverse {
        a.kw = match a.kw {
            SelfKw::Normal | SelfKw::Stretch if stacking_axis => SelfKw::End,
            SelfKw::FlexStart => SelfKw::End,
            SelfKw::FlexEnd => SelfKw::Start,
            other => other,
        };
    }
    a
}
