//! CSS Writing Modes 4: the `writing-mode` property and the logical
//! coordinate system every flow-relative property resolves against.
//!
//! [`WritingSpace`] pairs an element's computed `writing-mode` with its
//! `direction` and maps the logical edges, corners and axes of CSS Logical
//! Properties 1 to the physical ones (`top`, `right`, `bottom`, `left`,
//! `width`, `height`). The cascade resolves logical declarations through it,
//! and layout reads it to place lines and boxes along the right axes.

use crate::prop_id::PropId;
use crate::style::{Direction, InheritedStyle};

/// Computed `writing-mode` (CSS Writing Modes 4 §3.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WritingMode {
    #[default]
    HorizontalTb,
    VerticalRl,
    VerticalLr,
    SidewaysRl,
    SidewaysLr,
}

impl WritingMode {
    /// Lines run vertically: the inline axis is the physical y axis.
    pub fn is_vertical(self) -> bool {
        !matches!(self, Self::HorizontalTb)
    }

    /// Blocks progress right to left.
    pub fn is_block_rtl(self) -> bool {
        matches!(self, Self::VerticalRl | Self::SidewaysRl)
    }

    /// The inline-start edge is the physical bottom (vertical) or right (horizontal) edge.
    pub fn is_inline_reversed(self, dir: Direction) -> bool {
        matches!(self, Self::SidewaysLr) ^ (dir == Direction::Rtl)
    }

    /// The computed keyword; legacy SVG 1.1 values compute to their CSS equivalents (§3.1.1).
    pub fn parse(word: &str) -> Option<Self> {
        Some(match word.to_ascii_lowercase().as_str() {
            "horizontal-tb" | "lr" | "lr-tb" | "rl" | "rl-tb" => Self::HorizontalTb,
            "vertical-rl" | "tb" | "tb-rl" => Self::VerticalRl,
            "vertical-lr" => Self::VerticalLr,
            "sideways-rl" => Self::SidewaysRl,
            "sideways-lr" => Self::SidewaysLr,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::HorizontalTb => "horizontal-tb",
            Self::VerticalRl => "vertical-rl",
            Self::VerticalLr => "vertical-lr",
            Self::SidewaysRl => "sideways-rl",
            Self::SidewaysLr => "sideways-lr",
        }
    }
}

/// A flow-relative edge (CSS Logical 1 §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LogicalEdge {
    BlockStart,
    InlineEnd,
    BlockEnd,
    InlineStart,
}

/// A flow-relative axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LogicalAxis {
    Inline,
    Block,
}

/// Physical side indices used across the crate: `[top, right, bottom, left]`.
pub const TOP: usize = 0;
pub const RIGHT: usize = 1;
pub const BOTTOM: usize = 2;
pub const LEFT: usize = 3;

/// A physical side name in the same clockwise order as `EdgeSizes::sides`.
pub fn side_index(name: &str) -> Option<usize> {
    match name {
        "top" => Some(TOP),
        "right" => Some(RIGHT),
        "bottom" => Some(BOTTOM),
        "left" => Some(LEFT),
        _ => None,
    }
}

/// The zero-cost logical↔physical mapper shared by the cascade and layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WritingSpace {
    pub mode: WritingMode,
    pub dir: Direction,
}

impl WritingSpace {
    pub fn new(mode: WritingMode, dir: Direction) -> Self {
        WritingSpace { mode, dir }
    }

    /// The writing space of a computed style.
    pub fn of(style: &InheritedStyle) -> Self {
        WritingSpace { mode: style.writing_mode(), dir: style.direction }
    }

    pub fn inline_is_y(self) -> bool {
        self.mode.is_vertical()
    }

    /// Physical side indices of the logical edges
    /// `[block-start, inline-end, block-end, inline-start]`.
    pub fn logical_to_physical_edges(self) -> [usize; 4] {
        let (bs, be) = match self.mode {
            WritingMode::HorizontalTb => (TOP, BOTTOM),
            WritingMode::VerticalRl | WritingMode::SidewaysRl => (RIGHT, LEFT),
            WritingMode::VerticalLr | WritingMode::SidewaysLr => (LEFT, RIGHT),
        };
        let reversed = self.mode.is_inline_reversed(self.dir);
        let (is, ie) = match (self.mode.is_vertical(), reversed) {
            (false, false) => (LEFT, RIGHT),
            (false, true) => (RIGHT, LEFT),
            (true, false) => (TOP, BOTTOM),
            (true, true) => (BOTTOM, TOP),
        };
        [bs, ie, be, is]
    }

    /// Physical side index of one logical edge.
    pub fn physical_side(self, edge: LogicalEdge) -> usize {
        let e = self.logical_to_physical_edges();
        match edge {
            LogicalEdge::BlockStart => e[0],
            LogicalEdge::InlineEnd => e[1],
            LogicalEdge::BlockEnd => e[2],
            LogicalEdge::InlineStart => e[3],
        }
    }

    /// True when the logical axis maps to the physical width.
    pub fn axis_is_width(self, axis: LogicalAxis) -> bool {
        (axis == LogicalAxis::Inline) != self.inline_is_y()
    }

    /// Physical corner index (`[top-left, top-right, bottom-right, bottom-left]`)
    /// of the corner between a block edge and an inline edge (`border-start-end-radius`, ...).
    pub fn physical_corner(self, block: LogicalEdge, inline: LogicalEdge) -> usize {
        let (b, i) = (self.physical_side(block), self.physical_side(inline));
        let (vert, horiz) = if b == TOP || b == BOTTOM { (b, i) } else { (i, b) };
        match (vert, horiz) {
            (TOP, LEFT) => 0,
            (TOP, _) => 1,
            (_, RIGHT) => 2,
            _ => 3,
        }
    }

    /// The physical longhand a flow-relative longhand sets in this writing space.
    pub fn resolve_logical_prop(self, lp: crate::logical::LogicalProp) -> PropId {
        lp.resolve(self)
    }
}

/// True once layout lays out vertical lines. Until then flow-relative properties
/// resolve against `horizontal-tb`, the only flow layout builds, so the physical
/// sides the cascade sets agree with the boxes layout produces; the computed
/// `writing-mode` stays observable either way. The layout lane that implements
/// vertical flow turns this on.
pub const LAYOUT_SUPPORTS_VERTICAL_FLOW: bool = true;

impl InheritedStyle {
    /// The writing space flow-relative properties resolve against (see
    /// [`LAYOUT_SUPPORTS_VERTICAL_FLOW`]).
    pub fn used_writing_space(&self) -> WritingSpace {
        if LAYOUT_SUPPORTS_VERTICAL_FLOW {
            self.writing_space()
        } else {
            WritingSpace::new(WritingMode::HorizontalTb, self.direction)
        }
    }

    /// Computed `writing-mode` (stored with the extended inherited properties).
    pub fn writing_mode(&self) -> WritingMode {
        self.ext
            .as_ref()
            .and_then(|e| e.extra(PropId::WritingMode))
            .and_then(WritingMode::parse)
            .unwrap_or_default()
    }

    /// The element's writing space (`writing-mode` + `direction`).
    pub fn writing_space(&self) -> WritingSpace {
        WritingSpace::of(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_corners_and_axes_follow_the_writing_mode() {
        let ws = |m, rtl| WritingSpace::new(m, if rtl { Direction::Rtl } else { Direction::Ltr });
        assert_eq!(ws(WritingMode::HorizontalTb, false).logical_to_physical_edges(), [TOP, RIGHT, BOTTOM, LEFT]);
        assert_eq!(ws(WritingMode::HorizontalTb, true).logical_to_physical_edges(), [TOP, LEFT, BOTTOM, RIGHT]);
        assert_eq!(ws(WritingMode::VerticalRl, false).logical_to_physical_edges(), [RIGHT, BOTTOM, LEFT, TOP]);
        assert_eq!(ws(WritingMode::VerticalLr, true).logical_to_physical_edges(), [LEFT, TOP, RIGHT, BOTTOM]);
        assert_eq!(ws(WritingMode::SidewaysLr, false).logical_to_physical_edges(), [LEFT, TOP, RIGHT, BOTTOM], "sideways-lr: inline-start is bottom");
        assert_eq!(ws(WritingMode::SidewaysRl, false).logical_to_physical_edges(), [RIGHT, BOTTOM, LEFT, TOP]);
        let vrl = ws(WritingMode::VerticalRl, false);
        assert!(!vrl.axis_is_width(LogicalAxis::Inline), "vertical inline axis is the height");
        assert_eq!(vrl.physical_corner(LogicalEdge::BlockStart, LogicalEdge::InlineStart), 1, "start-start is top-right in vertical-rl");
        assert_eq!(ws(WritingMode::HorizontalTb, true).physical_corner(LogicalEdge::BlockEnd, LogicalEdge::InlineStart), 2);
        assert_eq!(WritingMode::parse("tb-rl"), Some(WritingMode::VerticalRl), "SVG 1.1 alias");
        assert_eq!(WritingMode::parse("lr"), Some(WritingMode::HorizontalTb));
        assert!(WritingMode::parse("vertical").is_none());
    }
}
