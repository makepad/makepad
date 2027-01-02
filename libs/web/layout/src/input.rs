#![forbid(unsafe_code)]
//! The styled tree layout reads. The caller builds it from its document, so
//! this crate never depends on the DOM.

use crate::paintable::PaintContent;
use makepad_web_css::ComputedStyle;
use makepad_web_types::Size;
use std::sync::Arc;

/// The caller's key for a node; it comes back in the layout output and in
/// hit-test results.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LayoutNodeId(pub u32);

/// HTML table spans. A zero row span reaches the end of the row group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableSpan {
    pub cols: u16,
    pub rows: u16,
}

impl TableSpan {
    pub const ONE: Self = Self { cols: 1, rows: 1 };
}

impl Default for TableSpan {
    fn default() -> Self {
        Self::ONE
    }
}

/// The marker box of a list item, computed by the caller: its text (from
/// `list-style-type` and the `list-item` counter, or from the `::marker`
/// pseudo-element's `content`) and the `::marker` style when it has one.
#[derive(Clone, Debug, PartialEq)]
pub struct MarkerInput {
    pub text: String,
    /// `None` takes the list item's own style. A marker must not reserve
    /// space for another computed style in every element and text input.
    pub style: Option<Arc<ComputedStyle>>,
    /// Generated `content` supplies its own spacing next to the list item.
    pub from_content: bool,
}

/// The natural dimensions of a replaced picture (CSS Images 3 §5.1).
/// Either axis can be absent, even when the picture supplies an aspect ratio.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NaturalDims {
    pub width: Option<f32>,
    pub height: Option<f32>,
    /// Width divided by height, finite and positive when present.
    pub ratio: Option<f32>,
}

/// One picture or control, shared by the styled input and the persistent tree.
/// A pending picture or frame can have a size before it has a drawable source.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReplacedInput {
    pub intrinsic_size: Option<Size>,
    /// When present, layout uses these dimensions. Paint still receives `intrinsic_size`.
    pub natural: Option<NaturalDims>,
    pub content: Option<PaintContent>,
}

impl ReplacedInput {
    /// The box kind that participates in sizing and in layout reuse.
    pub fn content_for(&self, tag: &str) -> Option<&PaintContent> {
        if let Some(content) = &self.content { return Some(content); }
        if self.intrinsic_size.is_none() && self.natural.is_none() { return None; }
        if tag.eq_ignore_ascii_case("iframe") || tag.eq_ignore_ascii_case("frame") {
            Some(&PaintContent::Frame)
        } else {
            Some(&PaintContent::Replaced)
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LayoutInputNode {
    Element {
        id: LayoutNodeId,
        /// The element's local name; `br` breaks the line and `body`
        /// lends its background to the canvas.
        tag: makepad_compact_str::CompactStr,
        /// Printing and sizing detach on write with Arc::make_mut.
        style: Arc<ComputedStyle>,
        children: Vec<LayoutInputNode>,
        table_span: TableSpan,
        replaced: ReplacedInput,
        /// The marker of a `display: list-item` element; `None` draws none.
        marker: Option<Box<MarkerInput>>,
    },
    /// A text node; it takes the style of its parent element.
    Text { id: LayoutNodeId, text: String },
}

const _: () = assert!(std::mem::size_of::<LayoutInputNode>() <= 128);

impl LayoutInputNode {
    /// An element that is not replaced.
    pub fn element(
        id: u32,
        tag: &str,
        style: ComputedStyle,
        children: Vec<LayoutInputNode>,
    ) -> Self {
        LayoutInputNode::Element {
            id: LayoutNodeId(id),
            tag: tag.into(),
            style: Arc::new(style),
            children,
            table_span: TableSpan::ONE,
            replaced: ReplacedInput::default(),
            marker: None,
        }
    }

    pub fn text(id: u32, text: &str) -> Self {
        LayoutInputNode::Text { id: LayoutNodeId(id), text: text.to_string() }
    }

    pub fn id(&self) -> LayoutNodeId {
        match self {
            LayoutInputNode::Element { id, .. } | LayoutInputNode::Text { id, .. } => *id,
        }
    }
}

impl Drop for LayoutInputNode {
    fn drop(&mut self) {
        let Self::Element { children, .. } = self else { return };
        // Empty each child's vector before its destructor runs.
        let mut pending = std::mem::take(children);
        while let Some(mut item) = pending.pop() {
            if let Self::Element { children, .. } = &mut item {
                pending.append(children);
            }
        }
    }
}
