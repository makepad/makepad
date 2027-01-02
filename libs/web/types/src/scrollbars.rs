#![forbid(unsafe_code)]
//! The scrollbars of a scrollport as its style and layout resolve them. The viewport's travel
//! beside the page's ink, never inside it, so whoever shows the page draws them at the scroll
//! it shows.

use crate::{BorderRadii, Color, DisplayItem, Point, Rect, Size};

/// When the track of one axis shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollTrack {
    /// While the content overflows.
    #[default]
    Auto,
    Always,
    /// `overflow: hidden | clip`, or `scrollbar-width: none`.
    Never,
}

/// The default is the host's own overlay bars, which take no space from the page.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Scrollbars {
    /// Across, then down.
    pub tracks: [ScrollTrack; 2],
    /// The breadth of a track that has a gutter of its own; 0 for overlay bars.
    pub thickness: f32,
    /// `scrollbar-color`: thumb, then track. `None` leaves the colors to the host.
    pub colors: Option<[Color; 2]>,
    /// The vertical bar is at the left edge.
    pub left: bool,
    /// What the gutters take from the box on each axis.
    pub gutters: Size,
    /// The axis scrolls from `-extent` to 0, its overflow growing to the left or up.
    pub reversed: [bool; 2],
}

impl Scrollbars {
    /// Whether every length can be drawn: a page's process is not trusted to send sane ones.
    pub fn is_valid(&self) -> bool {
        [self.thickness, self.gutters.width, self.gutters.height].iter().all(|v| v.is_finite() && *v >= 0.0)
    }

    /// The same bars on a page drawn `ratio` times larger.
    pub fn scaled(&self, ratio: f32) -> Self {
        let gutters = Size::new(self.gutters.width * ratio, self.gutters.height * ratio);
        Self { thickness: self.thickness * ratio, gutters, ..*self }
    }

    /// The scrollport of a box of size `outer`, inside the gutters.
    pub fn port(&self, outer: Size) -> Size {
        Size::new((outer.width - self.gutters.width).max(0.0), (outer.height - self.gutters.height).max(0.0))
    }

    /// The smallest scroll offset of `axis` when it can scroll `extent`.
    pub fn min_scroll(&self, axis: usize, extent: f32) -> f32 {
        if self.reversed[axis] { -extent } else { 0.0 }
    }

    /// Whether the bar of `axis` shows when that axis can scroll `extent`.
    pub fn shows(&self, axis: usize, extent: f32) -> bool {
        match self.tracks[axis] {
            ScrollTrack::Auto => extent > 0.0,
            ScrollTrack::Always => true,
            ScrollTrack::Never => false,
        }
    }

    /// Paints the bars that have gutters as plain fills along the edges of `outer`, for ink that
    /// nothing scrolls by itself: inner scrollers, child frames and pictures of a page.
    pub fn paint(&self, outer: Rect, content: Size, scroll: Point, items: &mut Vec<DisplayItem>) {
        if !(self.thickness > 0.0 && outer.width > 0.0 && outer.height > 0.0) { return; }
        let port = self.port(Size::new(outer.width, outer.height));
        let (dx, dy) = ((content.width - port.width).max(0.0), (content.height - port.height).max(0.0));
        let (x, y) = (self.shows(0, dx), self.shows(1, dy));
        let thickness = outer.width.min(outer.height).min(self.thickness);
        let [thumb, track] = self.colors.unwrap_or([Color::rgb(120, 120, 120), Color::rgb(240, 240, 240)]);
        let mut bar = |axis: usize, length: f32, extent: f32, delta: f32, scroll: f32| {
            if length <= 0.0 { return; }
            let rect = |start, len| if axis == 0 {
                let x = outer.x + if y && self.left { thickness } else { 0.0 };
                Rect::new(x + start, outer.bottom() - thickness, len, thickness)
            } else {
                Rect::new(if self.left { outer.x } else { outer.right() - thickness }, outer.y + start, thickness, len)
            };
            items.push(DisplayItem::FillRect { rect: rect(0.0, length), color: track, radii: BorderRadii::ZERO });
            if delta > 0.0 {
                let len = (length * extent / (extent + delta)).max(thickness).min(length);
                let start = (length - len) * ((scroll - self.min_scroll(axis, delta)) / delta).clamp(0.0, 1.0);
                items.push(DisplayItem::FillRect { rect: rect(start, len), color: thumb, radii: BorderRadii::ZERO });
            }
        };
        if x { bar(0, outer.width - if y { thickness } else { 0.0 }, port.width, dx, scroll.x); }
        if y { bar(1, outer.height - if x { thickness } else { 0.0 }, port.height, dy, scroll.y); }
    }
}
