#![forbid(unsafe_code)]
//! One box of a [`LayoutTree`](super::LayoutTree): its place in the tree, its inputs, and its
//! fragment relative to its parent fragment. What few boxes have lives in [`RareLayoutBox`].

use super::arena::Occupant;
use crate::input::{MarkerInput, ReplacedInput, TableSpan};
use makepad_web_css::ComputedStyle;
use makepad_web_types::{DomNodeKey, Point, Size};
use std::sync::Arc;

/// No slot: an absent link or fragment.
pub(crate) const NONE: u32 = u32::MAX;

/// What made a box.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum BoxKind {
    /// An element's principal box.
    Element,
    /// A text node. It has no fragment of its own: its runs sit on its container's lines.
    Text,
    /// Generated `::before` content.
    Before,
    /// Generated `::after` content.
    After,
    /// A box layout made around inline, table or flex content. It is never in a child list.
    Anonymous,
    /// The anonymous block part of an inline box split around a block (CSS 2.1 §9.2.1.1).
    IbSplit,
}

impl BoxKind {
    /// Made by layout rather than by the caller.
    pub fn is_generated_by_layout(self) -> bool {
        matches!(self, BoxKind::Anonymous | BoxKind::IbSplit)
    }
}

/// Dirty bits. A queued box's inputs changed since the last layout.
pub(crate) mod dirty {
    /// Its own geometry inputs changed.
    pub const SELF_LAYOUT: u8 = 1 << 0;
    /// Its min-content and max-content contributions may have changed.
    pub const INTRINSIC: u8 = 1 << 1;
    /// Its child list changed, or a change of its own rebuilds boxes around it.
    pub const STRUCTURE: u8 = 1 << 2;
    /// Only what it paints changed.
    pub const PAINT: u8 = 1 << 3;
    /// A descendant has any of the bits above.
    pub const DESCENDANT: u8 = 1 << 4;
    /// It is on the tree's queue for the next layout.
    pub const QUEUED: u8 = 1 << 5;
    pub const OWN: u8 = SELF_LAYOUT | INTRINSIC | STRUCTURE | PAINT;
}

pub(crate) mod flag {
    /// A resize observer watches it.
    pub const OBSERVED: u8 = 1 << 0;
    /// It is on the tree's list of observed boxes.
    pub const OBSERVED_LISTED: u8 = 1 << 1;
    /// It is on the tree's list of scrolled boxes.
    pub const SCROLL_LISTED: u8 = 1 << 2;
}

/// A fragment after the first, of a box broken across columns or pages.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Fragment {
    pub paint: u32,
    pub offset: [f64; 2],
    pub size: [f32; 2],
}

/// What few boxes have. A box drops its allocation when every part is unset.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RareLayoutBox {
    pub replaced: Option<ReplacedInput>,
    pub table_span: TableSpan,
    pub marker: Option<MarkerInput>,
    /// Fragments after the first, in order (fragmentation in columns or pages).
    pub continuations: Vec<Fragment>,
    /// The anonymous boxes layout made directly under this box's fragments, in paint order.
    pub anonymous: Vec<u32>,
    /// The scroll offset of a scroll container, clamped to its range at each layout.
    pub scroll: Option<Point>,
    /// The border-box and content-box sizes last reported to a resize observer.
    pub observed: Option<[Size; 2]>,
}

impl RareLayoutBox {
    pub fn is_empty(&self) -> bool {
        self.replaced.is_none()
            && self.table_span == TableSpan::ONE
            && self.marker.is_none()
            && self.continuations.is_empty()
            && self.anonymous.is_empty()
            && self.scroll.is_none()
            && self.observed.is_none()
    }
}

/// One layout box. Links are slots: the tree keeps them pointing at live boxes.
///
/// The fragment is the box's first: its border-box origin relative to the border-box origin
/// of its parent fragment, kept in `f64` so a sum along any ancestor chain is exact and only
/// the final position rounds to `f32`. A parent moving leaves its descendants' fragments as
/// they are.
#[derive(Debug)]
pub struct LayoutBox {
    pub(crate) gen: u32,
    /// For an anonymous box: the box whose fragment holds it.
    pub(crate) parent: u32,
    pub(crate) first_child: u32,
    /// The previous sibling; the first child's is the last child, so appending is O(1).
    pub(crate) prev: u32,
    pub(crate) next: u32,
    pub(crate) dom: u32,
    /// Index of the first fragment in the last layout's output, or [`NONE`].
    pub(crate) paint: u32,
    pub(crate) kind: BoxKind,
    pub(crate) dirty: u8,
    pub(crate) flags: u8,
    pub(crate) size: [f32; 2],
    pub(crate) offset: [f64; 2],
    pub(crate) style: Option<Arc<ComputedStyle>>,
    /// An element's tag or a text node's text.
    pub(crate) label: Option<Arc<str>>,
    pub(crate) rare: Option<Box<RareLayoutBox>>,
}

impl Occupant for LayoutBox {
    fn gen(&self) -> u32 {
        self.gen
    }
}

impl LayoutBox {
    pub(crate) fn new(gen: u32, kind: BoxKind, dom: u32, label: Option<Arc<str>>, style: Option<Arc<ComputedStyle>>) -> Self {
        Self {
            gen, parent: NONE, first_child: NONE, prev: NONE, next: NONE, dom, paint: NONE, kind,
            dirty: 0, flags: 0, size: [0.0; 2], offset: [0.0; 2], style, label, rare: None,
        }
    }

    pub fn kind(&self) -> BoxKind {
        self.kind
    }

    /// The document node the box belongs to; `None` for generated content and layout's boxes.
    pub fn dom_key(&self) -> Option<DomNodeKey> {
        (self.dom != NONE).then_some(DomNodeKey(self.dom))
    }

    /// `None` for a text box, which takes its parent's style.
    pub fn style(&self) -> Option<&Arc<ComputedStyle>> {
        self.style.as_ref()
    }

    /// An element's tag.
    pub fn tag(&self) -> Option<&str> {
        match self.kind {
            BoxKind::Element => self.label.as_deref(),
            BoxKind::Before => Some("::before"),
            BoxKind::After => Some("::after"),
            _ => None,
        }
    }

    /// A text box's text.
    pub fn text(&self) -> Option<&str> {
        if self.kind == BoxKind::Text { self.label.as_deref() } else { None }
    }

    /// Whether the last layout gave the box a fragment.
    pub fn has_fragment(&self) -> bool {
        self.paint != NONE
    }

    /// The first fragment's border-box size, as of the last layout.
    pub fn size(&self) -> Size {
        Size::new(self.size[0], self.size[1])
    }

    /// The first fragment's border-box origin relative to its parent fragment's, exact.
    pub fn offset(&self) -> [f64; 2] {
        self.offset
    }

    /// Whether this box's inputs, or a descendant's, changed since the last layout.
    pub fn needs_layout(&self) -> bool {
        self.dirty & (dirty::OWN | dirty::DESCENDANT) != 0
    }

    pub(crate) fn rare(&self) -> Option<&RareLayoutBox> {
        self.rare.as_deref()
    }

    /// Edits the rare parts, allocating them only while one is set.
    pub(crate) fn edit_rare<R>(&mut self, edit: impl FnOnce(&mut RareLayoutBox) -> R) -> R {
        let rare = self.rare.get_or_insert_with(Default::default);
        let out = edit(rare);
        if rare.is_empty() {
            self.rare = None;
        }
        out
    }

    pub(crate) fn clear_fragment(&mut self) {
        self.paint = NONE;
        self.size = [0.0; 2];
        self.offset = [0.0; 2];
        if self.rare.as_ref().is_some_and(|r| !r.continuations.is_empty()) {
            self.edit_rare(|r| r.continuations.clear());
        }
    }
}
