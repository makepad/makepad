#![forbid(unsafe_code)]

//! The layout output ([`PaintableTree`]) and the fragment tree the
//! formatting contexts build it from.

use crate::anchor_scroll::{AnchorScroll, ScrollTries};
use crate::box_tree::BoxNode;
use crate::grid_place::GridAbsInfo;
use crate::input::LayoutNodeId;
use makepad_web_css::{map_point, ComputedStyle, Display, Position};
use makepad_web_types::{
    CanvasHandle, Color, EdgeSizes, FontSpec, FormControlKind, ImageHandle, Point, Rect, Size,
    SvgHandle, TextDecoration, VideoHandle,
};
use std::collections::HashMap;
use std::sync::Arc;

/// What a box draws inside its content box.
#[derive(Clone, Debug, PartialEq)]
pub enum PaintContent {
    /// A block, flex or atomic inline container.
    Box,
    /// An inline box (`<span>`). Its `border_box` is the union of its line
    /// fragments, which are the [`LineItem::InlineBox`] entries naming it.
    Inline,
    Image(ImageHandle),
    Svg(SvgHandle),
    Canvas(CanvasHandle),
    Video(VideoHandle),
    /// Interactive edits detach from any outstanding snapshots on write.
    Form(Arc<FormControlKind>),
    /// An embedded browsing context with its own CSS pixel scale.
    Frame,
    /// A replaced element the caller gave a size but no content handle.
    Replaced,
}

const _: () = assert!(std::mem::size_of::<PaintContent>() <= 24);

impl PaintContent {
    /// The form control this box draws, if it is one.
    pub fn form(&self) -> Option<&FormControlKind> {
        match self {
            PaintContent::Form(kind) => Some(kind),
            _ => None,
        }
    }
}

/// A run of text on one line. Coordinates are document pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct TextFragment {
    /// The text node the run comes from; `None` for a list marker.
    pub node: Option<LayoutNodeId>,
    /// Index of the box whose style the text has: its inline box, or the
    /// block container.
    pub owner: usize,
    /// `x`, `y` is the top-left of the glyphs' em box (baseline minus
    /// ascent); the height is ascent plus descent.
    pub rect: Rect,
    /// Before placing the line's block. A later move must round the
    /// original offset at the new origin, as a fresh layout does.
    pub local_y: f32,
    pub text: String,
    /// Index of the run's font in [`PaintableTree::font_table`]; read it with
    /// [`PaintableTree::fragment_font`].
    pub font_id: u32,
    pub color: Color,
    pub decoration: TextDecoration,
    /// What a shaping backend draws for this run, when it differs from `text`: the
    /// logical (unreversed) cursive text with a ZWJ on each edge a neighbour joins.
    /// `text` keeps the source scalars in visual order for selection and copy.
    pub shaping_text: Option<Arc<str>>,
    /// The writing mode of the column layout projected this run's line into; `None`
    /// for a horizontal line, whatever the computed writing mode. A projected run's
    /// `rect` is its physical cell: the used advance runs down (in `sideways-lr` up) it.
    pub projected_mode: Option<makepad_web_css::WritingMode>,
    /// A `text-combine-upright` composition: its glyphs run horizontally across its cell,
    /// compressed to the em when their natural advance is wider.
    pub combined: bool,
    /// An isolated fullwidth punctuation mark set in a half-width cell.
    pub trimmed: bool,
    /// Distance from the line's over edge to its baseline before projection.
    pub baseline_from_over: f32,
    /// The run's natural horizontal advance as layout measured it, before any projection
    /// and before justification, tabs or trimming changed its used advance.
    pub natural_horizontal_advance: f32,
    /// For the run that draws a lam-alef ligature split between two runs of one line: where
    /// the pair's joint extent starts, from this run's own start along the run's inline
    /// direction (its local x before any turn), and its length there. Zero `shaping_advance`
    /// for every other run, which draws in its own `rect`. Each run's `rect` stays its own
    /// hit box; the other run of the pair has an empty `shaping_text`.
    pub shaping_offset: f32,
    pub shaping_advance: f32,
}

const _: () = assert!(std::mem::size_of::<TextFragment>() <= 128);

impl TextFragment {
    /// Calls `visit(byte, scalar, joined_before, joined_after)` for each scalar of a
    /// logical cursive string (Unicode §9.2 joining types), in source order.
    pub fn visit_arabic_joins(logical: &str, visit: impl FnMut(usize, char, bool, bool)) {
        crate::inline_segs::visit_joins(logical, visit)
    }

    /// Whether cursive joins pass across `c` (joining type `T`: marks and most format
    /// characters), so a lam and an alef on either side of it still ligate.
    pub fn joins_transparently(c: char) -> bool {
        crate::inline_segs::joins_transparently(c)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LineItem {
    Text(TextFragment),
    /// One line's fragment of the inline box `node`; `rect` is its border box.
    InlineBox { node: usize, rect: Rect },
    /// An inline-block, inline-flex or replaced box sitting in the line.
    Atomic { node: usize },
}

#[derive(Clone, Debug, PartialEq)]
pub struct LineBox {
    pub rect: Rect,
    /// Document y of the baseline.
    pub baseline: f32,
    /// Original offset from the owner's border box. Repositioning adds
    /// this to the new origin before rounding to document coordinates.
    pub local_baseline: f32,
    /// In paint order: an inline box fragment precedes its contents.
    pub items: Vec<LineItem>,
}

/// A run of one resolved edge of a collapsed-border table: `rect` is the
/// painted strip, centred on the grid line, in document coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CollapsedSeg {
    pub rect: Rect,
    /// True for an edge between rows (drawn as a top border), false for one
    /// between columns (drawn as a left border).
    pub horizontal: bool,
    pub style: makepad_web_types::BorderStyle,
    pub color: Color,
}

/// The rarely set parts of a [`PaintNode`]. A node holds them only when one is set.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaintNodeRare {
    /// CSSOM View scroll extent from end padding and later column fragments.
    /// This does not enlarge the ink propagated to the parent fragment.
    pub padded_inflow: Size,
    /// Adjoining start and end margins, only when descendants contributed
    /// more than the box's own margins. Retain both signs for later joins.
    pub(crate) adjoining: Option<(Collapse, Collapse)>,
    /// Offset transform in coordinates relative to the transform origin.
    pub motion: Option<Arc<makepad_web_css::TransformOp>>,
    pub(crate) context_children: Option<Arc<makepad_web_css::FastSet<LayoutNodeId>>>,
    /// Margin amounts trimmed from each side, independent of the box position.
    pub trimmed_margins: EdgeSizes,
    /// List marker image and its rectangle in document coordinates.
    pub marker_image: Option<(makepad_web_types::PictureRef, Rect)>,
    /// Column rule strips in document coordinates.
    pub column_rules: Vec<CollapsedSeg>,
    /// Column rectangles in document coordinates.
    pub column_boxes: Vec<Rect>,
    /// The marker of a list item.
    pub marker: Option<TextFragment>,
    /// Top and bottom leading of the marker box outside its text or image.
    pub marker_leading: [f32; 2],
    /// For an out-of-flow box whose containing block lies outside a stacking
    /// context it sits in: that stacking context, which paints it.
    pub stacking_parent: Option<usize>,
    /// The natural size of a replaced element's content (image, canvas, svg).
    pub intrinsic_size: Option<Size>,
    /// A grid container's used explicit track sizes: `(columns, rows)`.
    pub grid_tracks: Option<(Vec<f32>, Vec<f32>)>,
    /// All used logical track sizes (columns, rows), including implicit tracks.
    pub grid_all_tracks: Option<(Vec<f32>, Vec<f32>)>,
    /// Explicit column and row ranges within `grid_all_tracks`.
    pub grid_explicit_range: Option<(std::ops::Range<usize>, std::ops::Range<usize>)>,
    /// On a `border-collapse: collapse` table: its resolved border edges,
    /// painted after the table's cells. Empty on every other box.
    pub collapsed_edges: Vec<CollapsedSeg>,
    /// On a horizontal `<fieldset>` with a top border: the margin box of its rendered
    /// legend, relative to the border box (HTML §15.5.4).
    pub fieldset_legend: Option<Rect>,
    /// On an anchored box: the default anchor layout placed it against.
    pub anchor_scroll: Option<AnchorScroll>,
    pub(crate) scroll_tries: Option<Box<ScrollTries>>,
}

impl PaintNodeRare {
    /// Flow results of a freshly laid out fragment with the same owner.
    pub fn copy_flow_from(&mut self, node: &PaintNode) {
        self.padded_inflow = node.rare.as_ref().map_or(Size::ZERO, |r| r.padded_inflow);
        self.adjoining = node.rare.as_ref().and_then(|r| r.adjoining);
        self.marker_leading = node.rare.as_ref().map_or([0.; 2], |r| r.marker_leading);
        self.fieldset_legend = node.fieldset_legend();
    }

    /// True when every part is unset, so a node needs no allocation for it.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

const FLAG_IB_WRAPPER: u8 = 1 << 0;
const FLAG_NON_VIEWPORT_FIXED: u8 = 1 << 1;
const FLAG_GROWING_FLEX_ROW: u8 = 1 << 2;
const FLAG_FIELDSET: u8 = 1 << 3;

/// One laid-out box. All rectangles are in document coordinates, before any
/// scrolling.
#[derive(Clone, Debug, PartialEq)]
pub struct PaintNode {
    /// Zero-based index of this fragment within its box.
    pub fragment_index: u16,
    /// Number of fragments of the box. Zero or one means unfragmented.
    pub fragment_count: u16,
    /// `None` for an anonymous box.
    pub id: Option<LayoutNodeId>,
    /// Position of the box in document order.
    pub tree_order: u32,
    /// The containing box. For an absolutely positioned box this is its
    /// containing block (the root for a fixed one), so overflow clips and
    /// scroll offsets of the ancestors on this chain are the ones that apply.
    pub parent: Option<usize>,
    /// The nearest inline box with an id that encloses this box on its container's lines; `None`
    /// for a box directly in its block container. Paint nests line items by this ancestry, never
    /// by where they sit on the line.
    pub inline_parent_id: Option<LayoutNodeId>,
    pub children: Box<[usize]>,
    pub style: Arc<ComputedStyle>,
    pub border_box: Rect,
    pub padding_box: Rect,
    /// Content origin in the parent document and available content size.
    /// For frames this is the child viewport size in child CSS pixels.
    pub content_box: Rect,
    /// The scrollable overflow area: the padding box joined with everything
    /// its contents cover.
    pub overflow_rect: Rect,
    pub scroll_offset: Point,
    /// The line boxes of a block container with inline content.
    pub lines: Box<[LineBox]>,
    pub content: PaintContent,
    /// `None` while every rare part is unset.
    pub(crate) rare: Option<Box<PaintNodeRare>>,
    /// `FLAG_*` bits.
    flags: u8,
}

const _: () = assert!(std::mem::size_of::<PaintNode>() <= 192);

/// Returns `(neg_x, neg_y)` indicating whether a scroll container's scrollable
/// overflow grows in the negative X (left) or negative Y (up) direction
/// (CSS Overflow 3 §2.2, Flexbox §9.4).
pub(crate) fn scroll_overflow_neg(style: &ComputedStyle) -> (bool, bool) {
    use crate::writing_flex_pos::{start_at_max, FlexAxes};
    if matches!(style.box_style.display, Display::Flex | Display::InlineFlex) {
        let axes = FlexAxes::new(style);
        if axes.main_x { (axes.main_flip(), axes.cross_flip()) } else { (axes.cross_flip(), axes.main_flip()) }
    } else {
        let ws = style.inherited.writing_space();
        (start_at_max(ws, true), start_at_max(ws, false))
    }
}

/// The legal offsets of one axis that can scroll `extent`: up to zero when it grows negative.
fn scroll_bounds(extent: f32, negative: bool) -> (f32, f32) {
    if negative { (0.0 - extent, 0.0) } else { (0.0, extent) }
}

fn clamp_scroll(value: f32, extent: f32, negative: bool) -> f32 {
    let (lo, hi) = scroll_bounds(extent, negative);
    let clamped = value.clamp(lo, hi);
    if clamped.is_nan() || clamped == 0.0 { 0.0 } else { clamped }
}

/// The `(min, max)` scroll offsets for the extents of both axes.
fn scroll_range(extent: Point, (neg_x, neg_y): (bool, bool)) -> (Point, Point) {
    let ((x0, x1), (y0, y1)) = (scroll_bounds(extent.x, neg_x), scroll_bounds(extent.y, neg_y));
    (Point::new(x0, y0), Point::new(x1, y1))
}

impl PaintNode {
    /// Transform operations in CSS order, including the resolved motion path.
    pub fn transform_list(&self) -> std::borrow::Cow<'_, [makepad_web_css::TransformOp]> {
        self.style.box_style.transform_list_with_motion(self.rare.as_ref().and_then(|r| r.motion.as_deref()))
    }

    /// The box used to resolve transform percentages and the transform origin.
    pub fn transform_reference_box(&self) -> Rect {
        match self.style.box_style.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::TransformBox)) {
            Some("content-box" | "fill-box") => self.content_rect(),
            _ => self.border_box,
        }
    }

    /// Content rectangle in the containing document's coordinate system.
    pub fn content_rect(&self) -> Rect {
        let mut r = self.content_box;
        if matches!(self.content, PaintContent::Frame) {
            let zoom = self.style.inherited.effective_zoom() as f32;
            r.width *= zoom;
            r.height *= zoom;
        }
        r
    }

    /// Positive and negative components at the start and end of the block
    /// when a descendant changes either of its own adjoining margin sets.
    pub fn adjoining_margins(&self) -> Option<[f32; 4]> {
        self.rare.as_ref()?.adjoining.map(|(a, b)| [a.pos, a.neg, b.pos, b.neg])
    }

    /// `scrollWidth` / `scrollHeight`.
    pub fn scroll_size(&self) -> Size {
        let mut size = self.overflow_size();
        if let Some(rare) = &self.rare {
            size.width = size.width.max(rare.padded_inflow.width);
            size.height = size.height.max(rare.padded_inflow.height);
        }
        size
    }

    fn overflow_size(&self) -> Size {
        let (neg_x, neg_y) = scroll_overflow_neg(&self.style);
        let w = if neg_x {
            (self.padding_box.right() - self.overflow_rect.x).max(self.padding_box.width)
        } else {
            (self.overflow_rect.right() - self.padding_box.x).max(self.padding_box.width)
        };
        let h = if neg_y {
            (self.padding_box.bottom() - self.overflow_rect.y).max(self.padding_box.height)
        } else {
            (self.overflow_rect.bottom() - self.padding_box.y).max(self.padding_box.height)
        };
        Size::new(w, h)
    }

    /// The legal scroll offsets `(min, max)` (CSS Overflow 3 §2.2): an axis whose overflow
    /// grows to the left or up scrolls from a negative minimum to zero, and `clip` does not
    /// scroll.
    pub fn scroll_range(&self) -> (Point, Point) {
        scroll_range(self.scroll_extent(), scroll_overflow_neg(&self.style))
    }

    fn scroll_extent(&self) -> Point {
        let mut max = self.max_scroll();
        if self.style.box_style.overflow_x == makepad_web_css::Overflow::Clip { max.x = 0.0; }
        if self.style.box_style.overflow_y == makepad_web_css::Overflow::Clip { max.y = 0.0; }
        max
    }

    /// The largest scroll offset.
    pub fn max_scroll(&self) -> Point {
        let s = self.overflow_size();
        Point::new(
            (s.width - self.padding_box.width).max(0.0),
            (s.height - self.padding_box.height).max(0.0),
        )
    }

    /// An empty inert placeholder slot used when an in-place local subtree splice
    /// releases old descendant slots.
    pub fn blank() -> Self {
        Self {
            fragment_index: 0,
            fragment_count: 0,
            id: None,
            tree_order: 0,
            parent: None,
            inline_parent_id: None,
            children: Box::default(),
            style: Arc::new(ComputedStyle::default()),
            border_box: Rect::default(),
            padding_box: Rect::default(),
            content_box: Rect::default(),
            overflow_rect: Rect::default(),
            scroll_offset: Point::ZERO,
            lines: Box::default(),
            content: PaintContent::Box,
            rare: None,
            flags: 0,
        }
    }

    /// True for a block-in-inline positioned wrapper created around a block inside an inline.
    pub fn is_ib_wrapper(&self) -> bool {
        self.flags & FLAG_IB_WRAPPER != 0
    }

    fn lays_out_items(&self) -> bool {
        let bs = &self.style.box_style;
        matches!(bs.display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
            && !(bs.misc.legacy_box && bs.misc.box_orient_vertical && bs.misc.std_line_clamp.is_some())
    }

    /// True for a `position: fixed` box resolved against an inline containing block.
    pub fn non_viewport_fixed(&self) -> bool {
        self.flags & FLAG_NON_VIEWPORT_FIXED != 0
    }

    /// This item's horizontal flex line had positive free space before flexing.
    pub fn growing_flex_row(&self) -> bool {
        self.flags & FLAG_GROWING_FLEX_ROW != 0
    }

    pub fn set_growing_flex_row(&mut self, on: bool) {
        self.set_flag(FLAG_GROWING_FLEX_ROW, on)
    }

    pub(crate) fn set_ib_wrapper(&mut self, on: bool) {
        self.set_flag(FLAG_IB_WRAPPER, on)
    }

    pub(crate) fn set_non_viewport_fixed(&mut self, on: bool) {
        self.set_flag(FLAG_NON_VIEWPORT_FIXED, on)
    }

    fn set_flag(&mut self, flag: u8, on: bool) {
        if on { self.flags |= flag } else { self.flags &= !flag }
    }

    /// True when any rare part is allocated.
    pub fn has_rare(&self) -> bool {
        self.rare.is_some()
    }

    /// Edits the rare parts: allocates them only when `edit` leaves one set, and drops
    /// them when it leaves none.
    pub fn edit_rare(&mut self, edit: impl FnOnce(&mut PaintNodeRare)) {
        match self.rare.as_deref_mut() {
            Some(rare) => {
                edit(rare);
                if rare.is_empty() { self.rare = None }
            }
            None => {
                let mut rare = PaintNodeRare::default();
                edit(&mut rare);
                if !rare.is_empty() { self.rare = Some(Box::new(rare)) }
            }
        }
    }

    /// Edits the rare parts if any are currently set, dropping the allocation if none remain.
    pub fn edit_rare_if_some(&mut self, edit: impl FnOnce(&mut PaintNodeRare)) {
        if let Some(rare) = self.rare.as_deref_mut() {
            edit(rare);
            if rare.is_empty() { self.rare = None }
        }
    }

    pub fn trimmed_margins(&self) -> EdgeSizes {
        self.rare.as_ref().map_or(EdgeSizes::ZERO, |r| r.trimmed_margins)
    }

    pub fn marker_image(&self) -> Option<(makepad_web_types::PictureRef, Rect)> {
        self.rare.as_ref()?.marker_image
    }

    pub fn column_rules(&self) -> &[CollapsedSeg] {
        self.rare.as_ref().map_or(&[], |r| &r.column_rules)
    }

    pub fn fieldset_legend(&self) -> Option<Rect> {
        self.rare.as_ref()?.fieldset_legend
    }

    /// Records the rendered legend of a `<fieldset>`, found once its children are placed.
    pub(crate) fn set_fieldset_legend(&mut self, legend: Rect) {
        self.rare.get_or_insert_with(Default::default).fieldset_legend = Some(legend);
    }

    pub fn column_boxes(&self) -> &[Rect] {
        self.rare.as_ref().map_or(&[], |r| &r.column_boxes)
    }

    pub fn marker(&self) -> Option<&TextFragment> {
        self.rare.as_ref()?.marker.as_ref()
    }

    /// The outside marker box, including its line-height leading.
    pub fn marker_rect(&self) -> Option<Rect> {
        let rare = self.rare.as_deref()?;
        let mut r = rare.marker.as_ref().map(|m| m.rect).or_else(|| rare.marker_image.map(|(_, rect)| rect))?;
        let [top, bottom] = rare.marker_leading;
        r.y -= top;
        r.height += top + bottom;
        Some(r)
    }

    pub fn marker_mut(&mut self) -> Option<&mut TextFragment> {
        self.rare.as_mut()?.marker.as_mut()
    }

    pub fn stacking_parent(&self) -> Option<usize> {
        self.rare.as_ref()?.stacking_parent
    }

    pub fn intrinsic_size(&self) -> Option<Size> {
        self.rare.as_ref()?.intrinsic_size
    }

    pub fn grid_tracks(&self) -> Option<&(Vec<f32>, Vec<f32>)> {
        self.rare.as_ref()?.grid_tracks.as_ref()
    }

    pub fn grid_all_tracks(&self) -> Option<&(Vec<f32>, Vec<f32>)> {
        self.rare.as_ref()?.grid_all_tracks.as_ref()
    }

    pub fn grid_explicit_range(&self) -> Option<&(std::ops::Range<usize>, std::ops::Range<usize>)> {
        self.rare.as_ref()?.grid_explicit_range.as_ref()
    }

    pub fn collapsed_edges(&self) -> &[CollapsedSeg] {
        self.rare.as_ref().map_or(&[], |r| &r.collapsed_edges)
    }

    pub fn set_stacking_parent(&mut self, parent: Option<usize>) {
        self.edit_rare(|r| r.stacking_parent = parent)
    }

    pub fn set_marker_image(&mut self, image: Option<(makepad_web_types::PictureRef, Rect)>) {
        self.edit_rare(|r| r.marker_image = image)
    }
}

/// A registry range clipped to one text item. The inline coordinates are
/// document x (or y for a vertical line), before transforms and scrolling.
#[derive(Clone, Debug, PartialEq)]
pub struct HighlightRange {
    pub start: f32,
    pub end: f32,
    pub priority: i32,
    pub registration_order: usize,
    pub style: Arc<ComputedStyle>,
}

/// The exclusion uses the normal-flow position and used margins. Read the
/// border box live so translating a subtree does not invalidate its floats.
#[derive(Clone, Debug, PartialEq)]
struct FloatPlacement {
    node: usize,
    margin: EdgeSizes,
    shift: Point,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaintableTree {
    /// Index 0 is the root; children follow their parents.
    pub nodes: Vec<PaintNode>,
    pub viewport: Size,
    /// Origin inside the left and top gutters from this layout pass.
    viewport_origin: Point,
    /// The extent of the document, for scrolling the viewport.
    pub content_size: Size,
    pub viewport_scroll: Point,
    /// Overflow transferred from the body to the viewport, before the body's
    /// used overflow becomes visible. Scrollbar styling stays on the root.
    pub body_overflow: Option<(makepad_web_css::Overflow, makepad_web_css::Overflow)>,
    /// The canvas colour: the root's background, or else the body's.
    pub canvas_background: Color,
    /// The box whose background became the canvas colour.
    pub canvas_background_node: Option<usize>,
    /// Every distinct font of the tree's text, once; a [`TextFragment`] names its own by id.
    pub font_table: Vec<FontSpec>,
    /// Whether this document has a different origin from its embedding document.
    pub cross_origin_to_parent: bool,
    /// Laid-out child browsing contexts keyed by the parent's `<iframe>` `LayoutNodeId`.
    /// Painted at the iframe's exact stacking-order `Op::Content` slot inside its `content_box`.
    pub subframes: HashMap<LayoutNodeId, Arc<PaintableTree>>,
    /// Remote browsing contexts occupy a paint slot without contributing any child boxes.
    pub embedded_surfaces: HashMap<LayoutNodeId, makepad_web_types::SurfaceId>,
    /// Indices of `Position::Absolute | Position::Fixed` nodes in `nodes`, so local relayout
    /// can check in O(#OOF) whether an edited DOM subtree removed or hid an out-of-flow box
    /// whose containing block sits outside the spliced candidate.
    pub out_of_flow_nodes: Vec<usize>,
    /// Only formatting contexts with floats allocate a list. A local splice
    /// must keep both the replaced and replacement subtrees float-free.
    floats: makepad_web_css::FastMap<usize, Vec<FloatPlacement>>,
    pub(crate) scroll_tries: crate::anchor_scroll::ScrollIndex,
    /// An id belongs to exactly one map. Only fragmented boxes need a vector.
    index: makepad_web_css::FastMap<LayoutNodeId, usize>,
    fragmented: makepad_web_css::FastMap<LayoutNodeId, Vec<usize>>,
    highlights: makepad_web_css::FastMap<(usize, usize, usize), Vec<HighlightRange>>,
}

impl PaintableTree {
    pub(crate) fn empty(viewport: Size) -> Self {
        PaintableTree { viewport, canvas_background: Color::WHITE, ..PaintableTree::default() }
    }

    /// The laid-out scrollport, excluding any reserved scrollbar tracks.
    pub fn viewport_rect(&self) -> Rect {
        Rect::new(self.viewport_origin.x, self.viewport_origin.y, self.viewport.width, self.viewport.height)
    }

    /// Replace the document's highlight snapshot, keyed by (block, line, item).
    /// Resolve paint order and overlapping ranges of the same highlight once per
    /// update, so windowed painting only reads ranges on the visible text items.
    pub fn set_highlights(&mut self, ranges: impl IntoIterator<Item = ((usize, usize, usize), HighlightRange)>) {
        self.highlights.clear();
        for (key @ (block, line, item), mut range) in ranges {
            let Some(LineItem::Text(t)) = self.nodes.get(block).and_then(|b| b.lines.get(line))
                .and_then(|l| l.items.get(item)) else { continue };
            let (lo, hi) = if t.projected_mode.is_some() { (t.rect.y, t.rect.bottom()) } else { (t.rect.x, t.rect.right()) };
            if range.start < range.end && range.start < hi && range.end > lo {
                range.start = range.start.max(lo);
                range.end = range.end.min(hi);
                self.highlights.entry(key).or_default().push(range);
            }
        }
        for list in self.highlights.values_mut() {
            let order = |r: &HighlightRange| (r.priority, r.registration_order);
            list.sort_by(|a, b| order(a).cmp(&order(b)).then_with(|| a.start.total_cmp(&b.start)));
            list.dedup_by(|b, a| {
                if order(a) != order(b) || a.end < b.start || a.style != b.style { return false; }
                a.end = a.end.max(b.end);
                true
            });
        }
    }

    pub fn highlights(&self, key: (usize, usize, usize)) -> &[HighlightRange] {
        self.highlights.get(&key).map_or(&[], Vec::as_slice)
    }

    /// The font of a text run (or list marker) of this tree.
    pub fn fragment_font(&self, frag: &TextFragment) -> &FontSpec {
        &self.font_table[frag.font_id as usize]
    }

    pub fn root(&self) -> Option<&PaintNode> {
        self.nodes.first()
    }

    fn starts_bfc(&self, index: usize) -> bool {
        let node = &self.nodes[index];
        let Some(parent) = node.parent else { return true };
        let parent = &self.nodes[parent];
        // A fieldset's legend and anonymous content box are independent.
        (node.flags | parent.flags) & FLAG_FIELDSET != 0 || parent.lays_out_items()
            || node.style.is_out_of_flow() || crate::style_establishes_bfc(&node.style)
            || node.style.inherited.writing_mode() != parent.style.inherited.writing_mode()
    }

    /// The formatting context for the contents of `index`. Walk only the
    /// parent chain, including after a splice that recycled paint slots.
    pub fn bfc_root_of(&self, mut index: usize) -> usize {
        while !self.starts_bfc(index) {
            index = self.nodes[index].parent.unwrap();
        }
        index
    }

    /// Float indices in a known formatting context, in paint-tree order.
    /// Both lookup and checking the number of floats are constant time.
    pub fn floats_in_bfc(&self, root: usize) -> impl ExactSizeIterator<Item = usize> + '_ {
        self.floats.get(&root).map_or(&[][..], Vec::as_slice).iter().map(|f| f.node)
    }

    /// A removed out-of-flow subtree owns every formatting context
    /// that can contain one of its floats. Its slots may be reused.
    pub fn remove_float_contexts(&mut self, slots: &[usize]) {
        for slot in slots {
            if self.floats.is_empty() { break; }
            self.floats.remove(slot);
        }
    }

    /// Install complete formatting contexts together with their boxes.
    pub fn install_float_contexts(&mut self, source: &Self, slots: &HashMap<usize, usize>) {
        for (root, floats) in &source.floats {
            let Some(&next) = slots.get(root) else { continue };
            let placed = floats.iter().map(|f| FloatPlacement {
                node: slots[&f.node], margin: f.margin, shift: f.shift,
            }).collect();
            self.floats.insert(next, placed);
        }
    }

    /// Can an external float reach the lines of a local relayout candidate,
    /// either at its current height or after growing to `new_height`?
    pub fn float_overlaps(&self, candidate: usize, new_height: f32) -> bool {
        if self.floats.is_empty() { return false; }
        let node = &self.nodes[candidate];
        let Some(parent) = node.parent else { return false };
        let root = self.bfc_root_of(parent);
        let Some(floats) = self.floats.get(&root) else { return false };
        // Exclusions and lines meet before relative positioning. The
        // float retains its own shift, not its ancestors' translations.
        let displaced = |i: usize| std::iter::successors(Some(i), |&k| self.nodes[k].parent)
            .take_while(|&k| k != root).any(|k| {
                let b = &self.nodes[k].style.box_style;
                let v = &b.pos.inset;
                b.position == Position::Relative && !(v.left.is_auto() && v.right.is_auto() && v.top.is_auto() && v.bottom.is_auto())
            });
        if displaced(candidate) { return true; }
        let mut area = node.border_box;
        area.height = area.height.max(new_height);
        floats.iter().any(|f| {
            if f.node == candidate { return false; }
            if self.nodes[f.node].parent.is_some_and(displaced) { return true; }
            let b = self.nodes[f.node].border_box;
            let x = b.x - f.shift.x;
            let y = b.y - f.shift.y;
            x - f.margin.left.max(0.) < area.right() && x + b.width + f.margin.right.max(0.) > area.x
                && y - f.margin.top.max(0.) < area.bottom() && y + b.height + f.margin.bottom.max(0.) > area.y
        })
    }

    /// All boxes of this element, in flow order, including inline continuations.
    /// A lookup does not visit the fragmentation container or allocate.
    pub fn fragments_of(&self, id: LayoutNodeId) -> &[usize] {
        match self.index.get(&id) {
            Some(first) => std::slice::from_ref(first),
            None => self.fragmented.get(&id).map_or(&[], Vec::as_slice),
        }
    }

    /// Index of the first box generated by `id` (text nodes generate none).
    pub fn index_of(&self, id: LayoutNodeId) -> Option<usize> {
        self.fragments_of(id).first().copied()
    }

    pub(crate) fn record_fragment(&mut self, id: LayoutNodeId, idx: usize) {
        use std::collections::hash_map::Entry;
        if let Some(indices) = self.fragmented.get_mut(&id) {
            indices.push(idx);
            return;
        }
        match self.index.entry(id) {
            Entry::Vacant(slot) => { slot.insert(idx); }
            Entry::Occupied(slot) => { self.fragmented.insert(id, vec![slot.remove(), idx]); }
        }
    }

    /// Replaces the index entry for an unfragmented local subtree splice.
    pub fn set_index(&mut self, id: LayoutNodeId, idx: usize) {
        self.fragmented.remove(&id);
        self.index.insert(id, idx);
    }

    /// Retire just the replaced fragment, preserving the order of the others.
    pub fn remove_index_if(&mut self, id: LayoutNodeId, expected: usize) {
        if self.index.get(&id) == Some(&expected) {
            self.index.remove(&id);
        } else if let Some(indices) = self.fragmented.get_mut(&id) {
            let Some(at) = indices.iter().position(|&i| i == expected) else { return };
            indices.remove(at);
            if let [first] = indices[..] { self.set_index(id, first); }
        }
    }

    pub fn find(&self, id: LayoutNodeId) -> Option<&PaintNode> {
        self.index_of(id).map(|i| &self.nodes[i])
    }

    /// The border box in document coordinates.
    pub fn border_box(&self, id: LayoutNodeId) -> Option<Rect> {
        self.find(id).map(|n| n.border_box)
    }

    /// What scrolling moves the box `index` by: the scroll offsets of its
    /// ancestors, plus the viewport's unless the box is fixed.
    pub fn scroll_translation(&self, index: usize) -> Point {
        let mut t = Point::ZERO;
        let mut fixed = false;
        let mut cur = Some(index);
        while let Some(i) = cur {
            let n = &self.nodes[i];
            if i != index {
                t.x += n.scroll_offset.x;
                t.y += n.scroll_offset.y;
            }
            fixed |= self.is_viewport_fixed(i);
            cur = n.parent;
        }
        if !fixed {
            t.x += self.viewport_scroll.x;
            t.y += self.viewport_scroll.y;
        }
        t
    }

    /// Fixed fragments are parented directly to their containing block.
    pub fn is_viewport_fixed(&self, index: usize) -> bool {
        let n = &self.nodes[index];
        n.style.box_style.position == Position::Fixed
            && !n.non_viewport_fixed()
            && n.parent.is_none_or(|p| {
                let bs = &self.nodes[p].style.box_style;
                if p == 0 { !bs.establishes_root_cb() } else { !bs.establishes_abs_cb() }
            })
    }

    pub fn node_transform(&self, index: usize) -> Option<[f32; 6]> {
        let n = &self.nodes[index];
        if n.content == PaintContent::Inline { return None }
        let bs = &n.style.box_style;
        if !bs.has_transform() { return None; }
        makepad_web_css::resolve_transform_matrix(&n.transform_list(), &bs.fx.transform_origin, n.transform_reference_box())
    }

    /// What scrolling moves the box by after layout: its sticky offset, or for
    /// an anchored box the scrolling of its anchor.
    pub fn sticky_offset(&self, index: usize) -> Point {
        match self.nodes[index].style.box_style.position {
            Position::Sticky => crate::sticky::sticky_offset(self, index),
            _ => self.anchor_offset(index),
        }
    }

    /// How this box's sticky offset changes as the root viewport scrolls.
    pub fn sticky_scroll_dep(&self, index: usize) -> crate::sticky::StickyScrollDep {
        crate::sticky::sticky_scroll_dep(self, index)
    }

    /// The pure clamp of the sticky box `index` when only the root viewport's scroll moves
    /// it (no nested scroller, viewport-fixed or sticky ancestor); `None` otherwise.
    pub fn root_sticky_clamp(&self, index: usize) -> Option<crate::sticky::StickyClamp> {
        crate::sticky::root_sticky_clamp(self, index)
    }

    /// The bounds of the four border-box corners after all ancestor maps.
    pub fn bounding_client_rect(&self, id: LayoutNodeId) -> Option<Rect> {
        self.fragment_client_rect(self.index_of(id)?)
    }

    /// The client rectangle of a particular continuation, including its own ancestor maps.
    pub fn fragment_client_rect(&self, index: usize) -> Option<Rect> {
        let mut rect = self.nodes.get(index)?.border_box;
        let mut transformed = None;
        let mut cur = Some(index);
        let mut fixed = false;
        while let Some(i) = cur {
            let n = &self.nodes[i];
            let scroll = if i == index || i == 0 { Point::ZERO } else { n.scroll_offset };
            let transform = if n.content != PaintContent::Inline && n.style.box_style.has_transform() {
                let ops = n.transform_list();
                if ops.iter().any(makepad_web_css::TransformOp::is_3d) {
                    let m = crate::transform_3d::client_matrix(self, index);
                    return Some(bounds(corners(self.nodes[index].border_box).map(|p| {
                        let (x, y) = (f64::from(p.x), f64::from(p.y));
                        let row = |r: usize| m[r] * x + m[4 + r] * y + m[12 + r];
                        let w = row(3);
                        let scale = if w == 0.0 { 1.0 } else { w.recip() };
                        Point::new((row(0) * scale) as f32, (row(1) * scale) as f32)
                    })));
                }
                makepad_web_css::resolve_transform_matrix(&ops, &n.style.box_style.fx.transform_origin, n.transform_reference_box())
            } else { None };
            let sticky = self.sticky_offset(i);
            // Translation preserves the measured width and height. In particular,
            // do not subtract two large document coordinates to recover a row size.
            if transformed.is_none() && transform.is_none_or(|m| m[..4] == [1., 0., 0., 1.]) {
                let (dx, dy) = transform.map_or((0., 0.), |m| (m[4], m[5]));
                rect.x += dx + sticky.x - scroll.x;
                rect.y += dy + sticky.y - scroll.y;
            } else {
                for p in transformed.get_or_insert_with(|| corners(rect)) {
                    p.x -= scroll.x;
                    p.y -= scroll.y;
                    if let Some(m) = transform { *p = map_point(m, *p) }
                    p.x += sticky.x;
                    p.y += sticky.y;
                }
            }
            fixed |= self.is_viewport_fixed(i);
            cur = n.parent;
        }
        if let Some(points) = transformed { rect = bounds(points); }
        if !fixed {
            rect.x -= self.viewport_scroll.x;
            rect.y -= self.viewport_scroll.y;
        }
        Some(rect)
    }

    /// Scrolls a box; the offset is clamped to its scrollable range and returned.
    pub fn set_scroll_offset(&mut self, id: LayoutNodeId, offset: Point) -> Option<Point> {
        let index = self.index_of(id)?;
        let n = &self.nodes[index];
        let max = n.scroll_extent();
        let (neg_x, neg_y) = scroll_overflow_neg(&n.style);
        let clamped = Point::new(clamp_scroll(offset.x, max.x, neg_x), clamp_scroll(offset.y, max.y, neg_y));
        if n.scroll_offset != clamped {
            self.nodes[index].scroll_offset = clamped;
            self.update_scroll_tries(Some(id));
        }
        Some(clamped)
    }

    /// The document's legal scroll offsets `(min, max)`; negative where the root's overflow
    /// grows to the left or up.
    pub fn viewport_scroll_range(&self) -> (Point, Point) {
        scroll_range(self.viewport_scroll_extent(), self.viewport_scroll_neg())
    }

    fn viewport_scroll_extent(&self) -> Point {
        Point::new((self.content_size.width - self.viewport.width).max(0.0), (self.content_size.height - self.viewport.height).max(0.0))
    }

    fn viewport_scroll_neg(&self) -> (bool, bool) {
        self.nodes.first().map_or((false, false), |n| scroll_overflow_neg(&n.style))
    }

    /// Scrolls the viewport; the offset is clamped to the document and returned.
    pub fn set_viewport_scroll(&mut self, offset: Point) -> Point {
        let max = self.viewport_scroll_extent();
        let (neg_x, neg_y) = self.viewport_scroll_neg();
        let clamped = Point::new(clamp_scroll(offset.x, max.x, neg_x), clamp_scroll(offset.y, max.y, neg_y));
        if self.viewport_scroll != clamped {
            self.viewport_scroll = clamped;
            self.update_scroll_tries(None);
        }
        self.viewport_scroll
    }
}

/// A set of adjoining margins: the largest positive and the most negative.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Collapse {
    pub pos: f32,
    pub neg: f32,
}

impl Collapse {
    pub fn of(margin: f32) -> Self {
        Self { pos: margin.max(0.0), neg: margin.min(0.0) }
    }

    pub fn join(self, o: Self) -> Self {
        Self { pos: self.pos.max(o.pos), neg: self.neg.min(o.neg) }
    }

    pub fn value(self) -> f32 {
        self.pos + self.neg
    }
}

/// Static-position alignment rectangle and alignment factors for an out-of-flow
/// child of a flex or grid container (Flexbox §4.1, Grid §9).
#[derive(Clone, Copy, Debug)]
pub(crate) struct StaticAlign {
    /// Alignment rectangle relative to the holding fragment's border box.
    pub rect: Rect,
    /// Horizontal alignment factor: 0.0 = left, 0.5 = center, 1.0 = right.
    pub x: f32,
    /// Vertical alignment factor: 0.0 = top, 0.5 = center, 1.0 = bottom.
    pub y: f32,
    /// Align within inset-modified containing block when both insets are definite (Grid §9).
    pub align_in_cb: bool,
    /// When `safe` overflow alignment applies on x/y, the physical start factor (0.0 or 1.0).
    pub safe_x: Option<f32>,
    pub safe_y: Option<f32>,
}

/// An out-of-flow box waiting for its containing block, with the position
/// it would have had in flow.
pub(crate) struct AbsPending<'a> {
    pub b: &'a BoxNode<'a>,
    /// Nearest stacking context crossed on the way to the containing block.
    pub stacking_parent_order: Option<u32>,
    /// Relative to the border box of the fragment holding this entry.
    pub static_pos: Point,
    /// Static-position alignment for flex/grid out-of-flow children.
    pub static_align: Option<StaticAlign>,
    /// True when the static-position containing block is `direction: rtl`.
    pub rtl_static: bool,
    /// CSS `order` of an enclosing flex/grid item, for painting order (Flexbox 1 §5.4.1).
    pub flex_order: i32,
    /// Child index of the enclosing inline box inside the same fragment, for relative offsets.
    pub inline_owner: Option<usize>,
    /// Cumulative opacity inherited from hidden ancestors (e.g. `line-clamp` invisible boxes).
    pub inherited_opacity: f32,
}

impl<'a> AbsPending<'a> {
    pub(crate) fn new(b: &'a BoxNode<'a>, static_pos: Point) -> Self {
        Self { b, stacking_parent_order: None, static_pos, static_align: None, rtl_static: false, flex_order: 0, inline_owner: None, inherited_opacity: 1.0 }
    }
}

#[derive(Clone)]
pub(crate) struct FragText {
    pub node: Option<LayoutNodeId>,
    /// Child index of the inline box the text is in; `None` for the container.
    pub owner: Option<usize>,
    pub rect: Rect,
    pub text: String,
    /// Index into the layout's `FontSpecCache`.
    pub font_id: u32,
    pub color: Color,
    pub decoration: TextDecoration,
    /// Logical emission order on a bidi-reordered line (for `block-ellipsis`).
    pub logical_idx: u32,
    /// True when `text` was visually reversed from logical order (odd UAX #9 level).
    pub rtl_visual: bool,
    /// A `text-combine-upright` composition: one upright cell of a column.
    pub combined: bool,
    /// An isolated fullwidth punctuation mark set in a half-width cell.
    pub trimmed: bool,
}

#[derive(Clone)]
pub(crate) enum FragItem {
    Text(FragText),
    InlineBox { child: usize, rect: Rect },
    Atomic { child: usize },
}

#[derive(Clone)]
pub(crate) struct FragLine {
    pub rect: Rect,
    pub avail: f32,
    pub baseline: f32,
    pub items: Vec<FragItem>,
    /// Unused soft-hyphen break points on this line: `(item_idx, byte_offset, hyphen_char)`.
    pub soft_hyphens: Vec<(usize, usize, char)>,
    /// Logical cursive text of the line's shaping units, by their `logical_idx`.
    pub shaping: Option<Box<LineShaping>>,
    /// Set by a layout path that projected this line into a physical column.
    pub projection: Option<ProjectedLine>,
}

/// A laid-out box while layout runs. Positions are relative to the parent
/// fragment's border box; [`flatten`] makes them absolute.
pub(crate) struct Frag<'a> {
    pub cache: Option<Box<crate::frag_cache::Entry>>,
    /// Margin amounts trimmed from each side, independent of the box position.
    pub trimmed_margins: EdgeSizes,
    /// List marker image and its rectangle in border-box coordinates.
    pub marker_image: Option<(makepad_web_types::PictureRef, Rect)>,
    /// Column rule strips in content-box coordinates.
    pub column_rules: Vec<CollapsedSeg>,
    /// Column rectangles in content-box coordinates.
    pub column_boxes: Vec<Rect>,
    /// Zero-based index of this fragment within its box.
    pub fragment_index: u16,
    /// Number of fragments of the box. Zero or one means unfragmented.
    pub fragment_count: u16,
    /// Block offset from this box's first padding edge in the stitched flow.
    pub continuation_start: f32,
    /// Table edge strips in content-box coordinates until flattening.
    pub collapsed_edges: Vec<CollapsedSeg>,
    pub stacking_parent_order: Option<u32>,
    pub intrinsic_size: Option<Size>,
    pub grid_tracks: Option<Box<(Vec<f32>, Vec<f32>)>>,
    /// The physical grid area supplying the percentage inset basis for a grid item.
    pub grid_area_size: Option<Size>,
    pub grid_abspos: Option<Box<GridAbsInfo>>,
    pub id: Option<LayoutNodeId>,
    pub order: u32,
    pub style: Arc<ComputedStyle>,
    pub pos: Point,
    /// Border-box size.
    pub size: Size,
    pub margin: EdgeSizes,
    pub padding: EdgeSizes,
    pub border: EdgeSizes,
    /// The top and bottom margins as they collapse in a block formatting
    /// context: the box's own, joined with those of the children that
    /// adjoin them.
    pub mt: Collapse,
    pub mb: Collapse,
    /// An empty block whose top and bottom margins adjoin.
    pub collapse_through: bool,
    /// True when `mb` collapsed with a top margin that had clearance (CSS 2.1 §8.3.1).
    pub mb_has_clearance: bool,
    pub children: Vec<Frag<'a>>,
    pub lines: Vec<FragLine>,
    pub content: PaintContent,
    pub marker: Option<Box<FragText>>,
    pub marker_leading: [f32; 2],
    /// First and last baselines, from the border-box top.
    pub first_baseline: Option<f32>,
    pub last_baseline: Option<f32>,
    pub abs: Vec<AbsPending<'a>>,
    /// The content height was definite during layout: children's percentage
    /// `top`/`bottom` resolve against it (CSS 2.1 §9.4.3).
    pub definite_height: bool,
    /// Enclosing inline box child index in the parent's `children`, for
    /// propagating relative positioning of inline boxes.
    pub inline_parent: Option<usize>,
    /// CSS `order` of an enclosing flex/grid item for abspos paint-order sorting.
    pub flex_order: i32,
    pub growing_flex_row: bool,
    /// True for an anonymous relative-offset wrapper around an IB-split block child
    /// (offsets the split block without becoming an abspos containing block).
    pub is_ib_rel_wrapper: bool,
    /// True for a `position: fixed` box resolved against an inline containing block.
    pub non_viewport_fixed: bool,
    /// True for a `<fieldset>` box (independent formatting context for line-clamp).
    pub is_fieldset: bool,
    /// A `<legend>` with no content, or one within the top border, which no column parts.
    pub is_legend: bool,
    /// Rightmost x excluding hung trailing spaces for an inline box's scrollable overflow.
    pub hung_inline_max_right: Option<f32>,
    /// Unclamped in-flow content height (including trailing collapsed margins) for scroll containers.
    pub flow_height: f32,
    /// Last in-flow child's position before rounding in the border-box offset.
    pub flow_tail: f32,
    /// The relative-position displacement applied to this box (CSS Position 3 §3.3): its
    /// normal-flow border box is `pos - relative_shift`.
    pub relative_shift: Point,
    /// An anchored box's default anchor, as resolved when it was placed.
    pub anchor_scroll: Option<AnchorScroll>,
    pub scroll_tries: Option<Box<ScrollTries>>,
    /// A vertical box's first and last visible line baselines, when its own lines are
    /// physical columns.
    pub vertical_baselines: Option<VerticalBaselines>,
    /// Unbreakable content of a parallel flow that stays in the column it starts in and
    /// overflows it, rather than being cut there.
    pub keeps_column: bool,
}

/// The alignment baselines of a vertical box's first and last visible columns, in
/// physical border-box x (Box Alignment 3 §9).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VerticalBaselines {
    pub first: f32,
    pub last: f32,
}

impl<'a> Frag<'a> {
    pub fn new(b: &BoxNode<'_>) -> Self {
        let mut f = Self::bare(b.id, b.order, b.style.clone());
        f.is_ib_rel_wrapper = b.is_ib_rel_wrapper;
        f.is_fieldset = matches!(b.kind, crate::box_tree::BoxKind::Fieldset);
        f
    }

    pub fn bare(id: Option<LayoutNodeId>, order: u32, style: Arc<ComputedStyle>) -> Self {
        Frag {
            cache: None,
            collapsed_edges: Vec::new(),
            stacking_parent_order: None,
            intrinsic_size: None,
            grid_tracks: None,
            marker_image: None,
            column_rules: Vec::new(),
            column_boxes: Vec::new(),
            trimmed_margins: EdgeSizes::ZERO,
            fragment_index: 0,
            fragment_count: 0,
            continuation_start: 0.,
            grid_abspos: None,
            grid_area_size: None,
            id,
            order,
            style,
            pos: Point::ZERO,
            size: Size::ZERO,
            margin: EdgeSizes::ZERO,
            padding: EdgeSizes::ZERO,
            border: EdgeSizes::ZERO,
            mt: Collapse::default(),
            mb: Collapse::default(),
            collapse_through: false,
            mb_has_clearance: false,
            children: Vec::new(),
            lines: Vec::new(),
            content: PaintContent::Box,
            marker: None,
            marker_leading: [0.0; 2],
            first_baseline: None,
            last_baseline: None,
            abs: Vec::new(),
            definite_height: false,
            inline_parent: None,
            flex_order: 0,
            growing_flex_row: false,
            is_ib_rel_wrapper: false,
            non_viewport_fixed: false,
            is_fieldset: false,
            is_legend: false,
            hung_inline_max_right: None,
            flow_height: 0.0,
            flow_tail: 0.0,
            relative_shift: Point::ZERO,
            anchor_scroll: None,
            scroll_tries: None,
            vertical_baselines: None,
            keeps_column: false,
        }
    }
}

fn union(a: Rect, b: Rect) -> Rect {
    if b.width <= 0.0 && b.height <= 0.0 {
        return a;
    }
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

fn corners(r: Rect) -> [Point; 4] {
    [Point::new(r.x, r.y), Point::new(r.right(), r.y),
     Point::new(r.x, r.bottom()), Point::new(r.right(), r.bottom())]
}

fn bounds(corners: [Point; 4]) -> Rect {
    let (mut lo, mut hi) = (corners[0], corners[0]);
    for p in &corners[1..] {
        lo.x = lo.x.min(p.x);
        lo.y = lo.y.min(p.y);
        hi.x = hi.x.max(p.x);
        hi.y = hi.y.max(p.y);
    }
    Rect::new(lo.x, lo.y, hi.x - lo.x, hi.y - lo.y)
}

fn shift(r: Rect, by: Point) -> Rect {
    Rect::new(r.x + by.x, r.y + by.y, r.width, r.height)
}

fn mul_affine(m1: [f32; 6], m2: [f32; 6]) -> [f32; 6] {
    let [a1, b1, c1, d1, x1, y1] = m1;
    let [a2, b2, c2, d2, x2, y2] = m2;
    [
        a1 * a2 + c1 * b2,
        b1 * a2 + d1 * b2,
        a1 * c2 + c1 * d2,
        b1 * c2 + d1 * d2,
        a1 * x2 + c1 * y2 + x1,
        b1 * x2 + d1 * y2 + y1,
    ]
}

#[path = "paintable_emit.rs"]
mod emit;
#[cfg(test)]
pub(crate) use emit::flatten;
pub(crate) use emit::flatten_pass;
#[path = "paintable_shaping.rs"]
mod shaping;
pub(crate) use shaping::{before_cuts, marker_logical, rerecord_cuts, LineShaping, ProjectedLine, ShapingSource};

#[cfg(test)]
#[test]
fn scroll_clamp_normalizes_invalid_offsets_in_both_directions() {
    for negative in [false, true] {
        assert_eq!(clamp_scroll(f32::NAN, 60., negative).to_bits(), 0);
        assert_eq!(clamp_scroll(-0., 60., negative).to_bits(), 0);
    }
    assert_eq!(clamp_scroll(f32::NEG_INFINITY, 60., true), -60.);
    assert_eq!(clamp_scroll(f32::INFINITY, 60., false), 60.);
}

#[cfg(test)]
#[test]
fn clip_axis_is_not_programmatically_scrollable() {
    use crate::{compute_layout, LayoutInputNode};
    use makepad_web_css::{LengthOrAuto, Overflow};
    let mut style = ComputedStyle::default().anonymous_block();
    style.box_style.width = LengthOrAuto::px(100.);
    style.box_style.height = LengthOrAuto::px(100.);
    style.box_style.overflow_x = Overflow::Clip;
    style.box_style.overflow_y = Overflow::Auto;
    let mut content = ComputedStyle::default().anonymous_block();
    content.box_style.width = LengthOrAuto::px(400.);
    content.box_style.height = LengthOrAuto::px(400.);
    let port = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::element(2,"div",content, vec![])]);
    let root = LayoutInputNode::element(0, "div", ComputedStyle::default().anonymous_block(), vec![port]);
    let mut tree = compute_layout(&root, Size::new(500.,500.), &mut makepad_web_types::FixedTextMeasurer);
    let id = LayoutNodeId(1);
    let idx = tree.index_of(id).unwrap();
    let both = Point::new(40.,40.);
    assert_eq!(tree.set_scroll_offset(id, both), Some(Point::new(0.,40.)));
    Arc::make_mut(&mut tree.nodes[idx].style).box_style.overflow_x = Overflow::Hidden;
    assert_eq!(tree.set_scroll_offset(id, both), Some(both));
    let saved = tree.nodes[idx].scroll_offset;
    Arc::make_mut(&mut tree.nodes[idx].style).box_style.overflow_x = Overflow::Clip;
    assert_eq!(tree.set_scroll_offset(id, saved), Some(Point::new(0.,40.)));
    Arc::make_mut(&mut Arc::make_mut(&mut tree.nodes[idx].style).inherited).direction = makepad_web_css::Direction::Rtl;
    let rtl = tree.set_scroll_offset(id, Point::new(-40., 40.)).unwrap();
    assert_eq!(rtl, Point::new(0., 40.));
    assert!(!rtl.x.is_sign_negative());
}

#[cfg(test)]
#[test]
fn paint_node_and_content_sizes_meet_dod_gates() {
    use crate::{compute_layout, LayoutInputNode};
    assert!(std::mem::size_of::<LayoutInputNode>() <= 128, "{}", std::mem::size_of::<LayoutInputNode>());
    assert!(std::mem::size_of::<PaintNode>() <= 192, "{}", std::mem::size_of::<PaintNode>());
    assert!(std::mem::size_of::<PaintContent>() <= 24, "{}", std::mem::size_of::<PaintContent>());
    let block = || ComputedStyle::default().anonymous_block();
    let root = LayoutInputNode::element(0, "div", block(), vec![
        LayoutInputNode::element(1, "div", block(), vec![LayoutInputNode::text(2, "plain text")]),
        LayoutInputNode::element(3, "span", ComputedStyle::default(), vec![LayoutInputNode::text(4, "inline")]),
    ]);
    let tree = compute_layout(&root, Size::new(200., 200.), &mut makepad_web_types::FixedTextMeasurer);
    assert!(tree.nodes.len() >= 3);
    assert!(tree.nodes.iter().all(|n| !n.has_rare()), "plain boxes hold no rare parts");
    let mut node = tree.nodes[1].clone();
    node.set_stacking_parent(None);
    assert!(!node.has_rare(), "clearing an unset part allocates nothing");
    node.edit_rare(|_| {});
    assert!(!node.has_rare() && node == tree.nodes[1], "a no-op edit keeps PartialEq intact");
    node.set_stacking_parent(Some(0));
    assert_eq!((node.stacking_parent(), node.has_rare()), (Some(0), true));
    node.set_stacking_parent(None);
    assert!(!node.has_rare() && node == tree.nodes[1], "clearing the last part drops rare and restores equality");
}

#[cfg(test)]
#[test]
fn fragment_lookup_follows_flow_order_and_retires_only_the_replaced_box() {
    let mut tree = PaintableTree::default();
    let id = LayoutNodeId(7);
    for i in [3, 10, 4] {
        tree.record_fragment(id, i);
    }
    assert_eq!(tree.fragments_of(id), [3, 10, 4]);
    tree.remove_index_if(id, 10);
    tree.remove_index_if(id, 6);
    assert_eq!(tree.fragments_of(id), [3, 4]);
    tree.remove_index_if(id, 3);
    assert_eq!(tree.index_of(id), Some(4));
    tree.remove_index_if(id, 4);
    assert!(tree.fragments_of(id).is_empty());
    tree.record_fragment(id, 6);
    tree.record_fragment(id, 2);
    tree.set_index(id, 1);
    tree.record_fragment(id, 5);
    assert_eq!(tree.fragments_of(id), [1, 5]);
    tree.remove_index_if(id, 1);
    assert_eq!(tree.fragments_of(id), [5]);
    assert_eq!((tree.index.len(), tree.fragmented.len()), (1, 0));
}
