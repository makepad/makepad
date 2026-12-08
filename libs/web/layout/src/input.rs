//! The styled tree layout reads. The caller builds it from its document, so
//! this crate never depends on the DOM.

use makepad_web_css::ComputedStyle;
use makepad_web_types::{CanvasHandle, FormControlKind, ImageHandle, Size, SvgHandle, VideoHandle};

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
    /// `None` takes the list item's own style.
    pub style: Option<ComputedStyle>,
    /// Generated `content` supplies its own spacing next to the list item.
    pub from_content: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LayoutInputNode {
    Element {
        id: LayoutNodeId,
        /// The element's local name; `br` breaks the line and `body`
        /// lends its background to the canvas.
        tag: String,
        style: ComputedStyle,
        children: Vec<LayoutInputNode>,
        table_span: TableSpan,
        /// The natural size of a replaced element (an image's pixel size).
        intrinsic_size: Option<Size>,
        image: Option<ImageHandle>,
        svg: Option<SvgHandle>,
        canvas: Option<CanvasHandle>,
        video: Option<VideoHandle>,
        /// A form control drawn by the renderer; its children are not laid out.
        form: Option<FormControlKind>,
        /// The marker of a `display: list-item` element; `None` draws none.
        marker: Option<MarkerInput>,
    },
    /// A text node; it takes the style of its parent element.
    Text { id: LayoutNodeId, text: String },
}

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
            tag: tag.to_string(),
            style,
            children,
            table_span: TableSpan::ONE,
            intrinsic_size: None,
            image: None,
            svg: None,
            canvas: None,
            video: None,
            form: None,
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
