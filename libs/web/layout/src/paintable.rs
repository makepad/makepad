#![forbid(unsafe_code)]

//! The layout output ([`PaintableTree`]) and the fragment tree the
//! formatting contexts build it from.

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
    Form(FormControlKind),
    /// A replaced element the caller gave a size but no content handle.
    Replaced,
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

/// One laid-out box. All rectangles are in document coordinates, before any
/// scrolling.
#[derive(Clone, Debug, PartialEq)]
pub struct PaintNode {
    /// Margin amounts trimmed from each side, independent of the box position.
    pub trimmed_margins: EdgeSizes,
    /// List marker image and its rectangle in document coordinates.
    pub marker_image: Option<(makepad_web_types::PictureRef, Rect)>,
    /// Column rule strips in document coordinates.
    pub column_rules: Vec<CollapsedSeg>,
    /// Column rectangles in document coordinates.
    pub column_boxes: Vec<Rect>,
    /// Zero-based index of this fragment within its box.
    pub fragment_index: u16,
    /// Number of fragments of the box. Zero or one means unfragmented.
    pub fragment_count: u16,
    /// `None` for an anonymous box.
    pub id: Option<LayoutNodeId>,
    /// The containing box. For an absolutely positioned box this is its
    /// containing block (the root for a fixed one), so overflow clips and
    /// scroll offsets of the ancestors on this chain are the ones that apply.
    pub parent: Option<usize>,
    /// The nearest inline box with an id that encloses this box on its container's lines; `None`
    /// for a box directly in its block container. Paint nests line items by this ancestry, never
    /// by where they sit on the line.
    pub inline_parent_id: Option<LayoutNodeId>,
    pub children: Vec<usize>,
    /// Position of the box in document order.
    pub tree_order: u32,
    pub style: Arc<ComputedStyle>,
    pub border_box: Rect,
    pub padding_box: Rect,
    pub content_box: Rect,
    /// The scrollable overflow area: the padding box joined with everything
    /// its contents cover.
    pub overflow_rect: Rect,
    pub scroll_offset: Point,
    /// The line boxes of a block container with inline content.
    pub lines: Vec<LineBox>,
    pub content: PaintContent,
    /// The marker of a list item.
    pub marker: Option<TextFragment>,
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
    /// True for a block-in-inline positioned wrapper created around a block inside an inline.
    pub(crate) is_ib_wrapper: bool,
    /// True for a `position: fixed` box resolved against an inline containing block.
    pub(crate) non_viewport_fixed: bool,
}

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

fn clamp_scroll(value: f32, extent: f32, negative: bool) -> f32 {
    let clamped = if negative { value.clamp(-extent, 0.0) } else { value.clamp(0.0, extent) };
    if clamped == 0.0 { 0.0 } else { clamped }
}

impl PaintNode {
    /// `scrollWidth` / `scrollHeight`.
    pub fn scroll_size(&self) -> Size {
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

    /// The largest scroll offset.
    pub fn max_scroll(&self) -> Point {
        let s = self.scroll_size();
        Point::new(
            (s.width - self.padding_box.width).max(0.0),
            (s.height - self.padding_box.height).max(0.0),
        )
    }

    /// An empty inert placeholder slot used when an in-place local subtree splice
    /// releases old descendant slots.
    pub fn blank() -> Self {
        Self {
            trimmed_margins: EdgeSizes::default(),
            marker_image: None,
            column_rules: Vec::new(),
            column_boxes: Vec::new(),
            fragment_index: 0,
            fragment_count: 0,
            id: None,
            parent: None,
            inline_parent_id: None,
            children: Vec::new(),
            tree_order: 0,
            style: Arc::new(ComputedStyle::default()),
            border_box: Rect::default(),
            padding_box: Rect::default(),
            content_box: Rect::default(),
            overflow_rect: Rect::default(),
            scroll_offset: Point::ZERO,
            lines: Vec::new(),
            content: PaintContent::Box,
            marker: None,
            stacking_parent: None,
            intrinsic_size: None,
            grid_tracks: None,
            grid_all_tracks: None,
            grid_explicit_range: None,
            collapsed_edges: Vec::new(),
            is_ib_wrapper: false,
            non_viewport_fixed: false,
        }
    }

    pub fn is_ib_wrapper(&self) -> bool {
        self.is_ib_wrapper
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaintableTree {
    /// Index 0 is the root; children follow their parents.
    pub nodes: Vec<PaintNode>,
    pub viewport: Size,
    /// The extent of the document, for scrolling the viewport.
    pub content_size: Size,
    pub viewport_scroll: Point,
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
    /// Indices of `Position::Absolute | Position::Fixed` nodes in `nodes`, so local relayout
    /// can check in O(#OOF) whether an edited DOM subtree removed or hid an out-of-flow box
    /// whose containing block sits outside the spliced candidate.
    pub out_of_flow_nodes: Vec<usize>,
    index: HashMap<LayoutNodeId, usize>,
}

impl PaintableTree {
    pub(crate) fn empty(viewport: Size) -> Self {
        PaintableTree { viewport, canvas_background: Color::WHITE, ..PaintableTree::default() }
    }

    /// The font of a text run (or list marker) of this tree.
    pub fn fragment_font(&self, frag: &TextFragment) -> &FontSpec {
        &self.font_table[frag.font_id as usize]
    }

    pub fn root(&self) -> Option<&PaintNode> {
        self.nodes.first()
    }

    /// Index of the first box generated by `id` (text nodes generate none).
    pub fn index_of(&self, id: LayoutNodeId) -> Option<usize> {
        self.index.get(&id).copied()
    }

    /// Updates the index entry for `id` after an in-place local subtree splice.
    pub fn set_index(&mut self, id: LayoutNodeId, idx: usize) {
        self.index.insert(id, idx);
    }

    /// Removes the index entry for `id` when it still points at `expected`.
    pub fn remove_index_if(&mut self, id: LayoutNodeId, expected: usize) {
        if self.index.get(&id) == Some(&expected) {
            self.index.remove(&id);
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
            && !n.non_viewport_fixed
            && n.parent.is_none_or(|p| !self.nodes[p].style.box_style.establishes_abs_cb())
    }

    pub fn node_transform(&self, index: usize) -> Option<[f32; 6]> {
        let n = &self.nodes[index];
        if n.content == PaintContent::Inline { return None }
        let bs = &n.style.box_style;
        bs.transform_matrix(n.border_box)
    }

    pub fn sticky_offset(&self, index: usize) -> Point {
        crate::sticky::sticky_offset(self, index)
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
        let index = self.index_of(id)?;
        let mut rect = self.nodes[index].border_box;
        let mut transformed = None;
        let mut cur = Some(index);
        let mut fixed = false;
        while let Some(i) = cur {
            let n = &self.nodes[i];
            let scroll = if i == index || i == 0 { Point::ZERO } else { n.scroll_offset };
            let transform = self.node_transform(i);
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
        let mut max = n.max_scroll();
        if n.style.box_style.overflow_x == makepad_web_css::Overflow::Clip { max.x = 0.0; }
        if n.style.box_style.overflow_y == makepad_web_css::Overflow::Clip { max.y = 0.0; }
        let (neg_x, neg_y) = scroll_overflow_neg(&n.style);
        let clamped = Point::new(clamp_scroll(offset.x, max.x, neg_x), clamp_scroll(offset.y, max.y, neg_y));
        self.nodes[index].scroll_offset = clamped;
        Some(clamped)
    }

    /// Scrolls the viewport; the offset is clamped to the document and returned.
    pub fn set_viewport_scroll(&mut self, offset: Point) -> Point {
        let max_x = (self.content_size.width - self.viewport.width).max(0.0);
        let max_y = (self.content_size.height - self.viewport.height).max(0.0);
        let (neg_x, neg_y) = self.nodes.first().map_or((false, false), |n| scroll_overflow_neg(&n.style));
        self.viewport_scroll = Point::new(clamp_scroll(offset.x, max_x, neg_x), clamp_scroll(offset.y, max_y, neg_y));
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
}

pub(crate) enum FragItem {
    Text(FragText),
    InlineBox { child: usize, rect: Rect },
    Atomic { child: usize },
}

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
    /// Table edge strips in content-box coordinates until flattening.
    pub collapsed_edges: Vec<CollapsedSeg>,
    pub stacking_parent_order: Option<u32>,
    pub intrinsic_size: Option<Size>,
    pub grid_tracks: Option<(Vec<f32>, Vec<f32>)>,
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
    pub marker: Option<FragText>,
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
    /// True for an anonymous relative-offset wrapper around an IB-split block child
    /// (offsets the split block without becoming an abspos containing block).
    pub is_ib_rel_wrapper: bool,
    /// True for a `position: fixed` box resolved against an inline containing block.
    pub non_viewport_fixed: bool,
    /// True for a `<fieldset>` box (independent formatting context for line-clamp).
    pub is_fieldset: bool,
    /// Rightmost x excluding hung trailing spaces for an inline box's scrollable overflow.
    pub hung_inline_max_right: Option<f32>,
    /// Unclamped in-flow content height (including trailing collapsed margins) for scroll containers.
    pub flow_height: f32,
    /// The relative-position displacement applied to this box (CSS Position 3 §3.3): its
    /// normal-flow border box is `pos - relative_shift`.
    pub relative_shift: Point,
    /// A vertical box's first and last visible line baselines, when its own lines are
    /// physical columns.
    pub vertical_baselines: Option<VerticalBaselines>,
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
            first_baseline: None,
            last_baseline: None,
            abs: Vec::new(),
            definite_height: false,
            inline_parent: None,
            flex_order: 0,
            is_ib_rel_wrapper: false,
            non_viewport_fixed: false,
            is_fieldset: false,
            hung_inline_max_right: None,
            flow_height: 0.0,
            relative_shift: Point::ZERO,
            vertical_baselines: None,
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
pub(crate) use emit::flatten;
#[path = "paintable_shaping.rs"]
mod shaping;
pub(crate) use shaping::{before_cuts, marker_logical, rerecord_cuts, LineShaping, ProjectedLine, ShapingSource};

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
