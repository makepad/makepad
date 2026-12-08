//! The layout output ([`PaintableTree`]) and the fragment tree the
//! formatting contexts build it from.

use crate::box_tree::BoxNode;
use crate::input::LayoutNodeId;
use makepad_web_css::{map_point, ComputedStyle, Display, Position};
use makepad_web_types::{
    CanvasHandle, Color, EdgeSizes, FontSpec, FormControlKind, ImageHandle, Point, Rect, Size,
    SvgHandle, TextDecoration,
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
    pub font: FontSpec,
    pub color: Color,
    pub decoration: TextDecoration,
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
    /// `None` for an anonymous box.
    pub id: Option<LayoutNodeId>,
    /// The containing box. For an absolutely positioned box this is its
    /// containing block (the root for a fixed one), so overflow clips and
    /// scroll offsets of the ancestors on this chain are the ones that apply.
    pub parent: Option<usize>,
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
    /// On a `border-collapse: collapse` table: its resolved border edges,
    /// painted after the table's cells. Empty on every other box.
    pub collapsed_edges: Vec<CollapsedSeg>,
}

impl PaintNode {
    /// `scrollWidth` / `scrollHeight`.
    pub fn scroll_size(&self) -> Size {
        Size::new(
            (self.overflow_rect.right() - self.padding_box.x).max(self.padding_box.width),
            (self.overflow_rect.bottom() - self.padding_box.y).max(self.padding_box.height),
        )
    }

    /// The largest scroll offset.
    pub fn max_scroll(&self) -> Point {
        let s = self.scroll_size();
        Point::new(
            (s.width - self.padding_box.width).max(0.0),
            (s.height - self.padding_box.height).max(0.0),
        )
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
    index: HashMap<LayoutNodeId, usize>,
}

impl PaintableTree {
    pub(crate) fn empty(viewport: Size) -> Self {
        PaintableTree { viewport, canvas_background: Color::WHITE, ..PaintableTree::default() }
    }

    pub fn root(&self) -> Option<&PaintNode> {
        self.nodes.first()
    }

    /// Index of the first box generated by `id` (text nodes generate none).
    pub fn index_of(&self, id: LayoutNodeId) -> Option<usize> {
        self.index.get(&id).copied()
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
        n.style.box_style.position == Position::Fixed &&
            n.parent.is_none_or(|p| !self.nodes[p].style.box_style.establishes_abs_cb())
    }

    pub fn node_transform(&self, index: usize) -> Option<[f32; 6]> {
        let n = &self.nodes[index];
        if n.content == PaintContent::Inline { return None }
        let bs = &n.style.box_style;
        bs.transform_matrix(n.border_box)
    }

    pub fn sticky_offset(&self, index: usize) -> Point {
        let n = &self.nodes[index];
        let Some(parent) = n.parent else { return Point::ZERO };
        if n.style.box_style.position != Position::Sticky { return Point::ZERO }
        let mut port = Rect::new(self.viewport_scroll.x, self.viewport_scroll.y,
                                 self.viewport.width, self.viewport.height);
        let mut scrollport = None;
        let mut ancestors = Vec::new();
        let mut ancestor = Some(parent);
        while let Some(i) = ancestor {
            let a = &self.nodes[i];
            let bs = &a.style.box_style;
            if i != 0 && bs.is_scroll_container() {
                port = shift(a.padding_box, a.scroll_offset);
                scrollport = Some(i);
                break;
            }
            if self.is_viewport_fixed(i) {
                port.x = 0.0;
                port.y = 0.0;
                break;
            }
            if bs.position == Position::Sticky && a.parent.is_some() { ancestors.push(i) }
            ancestor = a.parent;
        }
        let axis = |pos: f32, size: f32, start: f32, extent: f32, lo: f32, hi: f32,
                    before: Option<f32>, after: Option<f32>| {
            let mut delta = 0.0_f32;
            if let Some(inset) = after {
                delta = delta.min(start + extent - inset - pos - size).max((lo - pos).min(0.0));
            }
            if let Some(inset) = before {
                delta = delta.max(start + inset - pos).min((hi - pos - size).max(0.0));
            }
            delta
        };
        let mut carried = Point::ZERO;
        let mut offset = Point::ZERO;
        // Nested sticky parts share the table's bounds. Track how far their
        // ancestors inside that table have already moved towards its edge.
        let mut previous_table = None;
        let mut table_origin = Point::ZERO;
        for i in ancestors.into_iter().rev().chain(std::iter::once(index)) {
            let n = &self.nodes[i];
            let parent = n.parent.unwrap();
            let cb = &self.nodes[parent];
            let table = match n.style.box_style.display {
                Display::TableCell | Display::TableRow | Display::TableRowGroup |
                Display::TableHeaderGroup | Display::TableFooterGroup =>
                    std::iter::successors(Some(parent), |&a| self.nodes[a].parent).find(|&a|
                        matches!(self.nodes[a].style.box_style.display, Display::Table | Display::InlineTable)),
                _ => None,
            };
            let containing = if let Some(t) = table {
                if previous_table != table { table_origin = carried }
                shift(self.nodes[t].border_box, Point::new(table_origin.x - carried.x, table_origin.y - carried.y))
            } else if Some(parent) == scrollport {
                union(cb.content_box, cb.overflow_rect)
            } else { cb.content_box };
            previous_table = table;
            let b = n.border_box;
            let inset = &n.style.box_style.inset;
            offset = Point::new(
                axis(b.x, b.width, port.x - carried.x, port.width, containing.x, containing.right(),
                     inset.left.resolve(port.width), inset.right.resolve(port.width)),
                axis(b.y, b.height, port.y - carried.y, port.height, containing.y, containing.bottom(),
                     inset.top.resolve(port.height), inset.bottom.resolve(port.height)),
            );
            carried.x += offset.x;
            carried.y += offset.y;
        }
        offset
    }

    /// The bounds of the four border-box corners after all ancestor maps.
    pub fn bounding_client_rect(&self, id: LayoutNodeId) -> Option<Rect> {
        let index = self.index_of(id)?;
        let b = self.nodes[index].border_box;
        let mut corners = corners(b);
        let mut cur = Some(index);
        let mut fixed = false;
        while let Some(i) = cur {
            let n = &self.nodes[i];
            let scroll = if i == index || i == 0 { Point::ZERO } else { n.scroll_offset };
            let transform = self.node_transform(i);
            let sticky = self.sticky_offset(i);
            for p in &mut corners {
                p.x -= scroll.x;
                p.y -= scroll.y;
                if let Some(m) = transform { *p = map_point(m, *p) }
                p.x += sticky.x;
                p.y += sticky.y;
            }
            fixed |= self.is_viewport_fixed(i);
            cur = n.parent;
        }
        let mut rect = bounds(corners);
        if !fixed {
            rect.x -= self.viewport_scroll.x;
            rect.y -= self.viewport_scroll.y;
        }
        Some(rect)
    }

    /// Scrolls a box; the offset is clamped to its scrollable range and returned.
    pub fn set_scroll_offset(&mut self, id: LayoutNodeId, offset: Point) -> Option<Point> {
        let index = self.index_of(id)?;
        let max = self.nodes[index].max_scroll();
        let clamped = Point::new(offset.x.max(0.0).min(max.x), offset.y.max(0.0).min(max.y));
        self.nodes[index].scroll_offset = clamped;
        Some(clamped)
    }

    /// Scrolls the viewport; the offset is clamped to the document and returned.
    pub fn set_viewport_scroll(&mut self, offset: Point) -> Point {
        let max_x = (self.content_size.width - self.viewport.width).max(0.0);
        let max_y = (self.content_size.height - self.viewport.height).max(0.0);
        self.viewport_scroll = Point::new(offset.x.max(0.0).min(max_x), offset.y.max(0.0).min(max_y));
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

/// An out-of-flow box waiting for its containing block, with the position
/// it would have had in flow.
pub(crate) struct AbsPending<'a> {
    pub b: &'a BoxNode<'a>,
    /// Nearest stacking context crossed on the way to the containing block.
    pub stacking_parent_order: Option<u32>,
    /// Relative to the border box of the fragment holding this entry.
    pub static_pos: Point,
}

pub(crate) struct FragText {
    pub node: Option<LayoutNodeId>,
    /// Child index of the inline box the text is in; `None` for the container.
    pub owner: Option<usize>,
    pub rect: Rect,
    pub text: String,
    pub font: FontSpec,
    pub color: Color,
    pub decoration: TextDecoration,
}

pub(crate) enum FragItem {
    Text(FragText),
    InlineBox { child: usize, rect: Rect },
    Atomic { child: usize },
}

pub(crate) struct FragLine {
    pub rect: Rect,
    pub baseline: f32,
    pub items: Vec<FragItem>,
}

/// A laid-out box while layout runs. Positions are relative to the parent
/// fragment's border box; [`flatten`] makes them absolute.
pub(crate) struct Frag<'a> {
    /// Table edge strips in content-box coordinates until flattening.
    pub collapsed_edges: Vec<CollapsedSeg>,
    pub stacking_parent_order: Option<u32>,
    pub intrinsic_size: Option<Size>,
    pub grid_tracks: Option<(Vec<f32>, Vec<f32>)>,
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
}

impl<'a> Frag<'a> {
    pub fn new(b: &BoxNode<'_>) -> Self {
        Self::bare(b.id, b.order, b.style.clone())
    }

    pub fn bare(id: Option<LayoutNodeId>, order: u32, style: Arc<ComputedStyle>) -> Self {
        Frag {
            collapsed_edges: Vec::new(),
            stacking_parent_order: None,
            intrinsic_size: None,
            grid_tracks: None,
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
            children: Vec::new(),
            lines: Vec::new(),
            content: PaintContent::Box,
            marker: None,
            first_baseline: None,
            last_baseline: None,
            abs: Vec::new(),
            definite_height: false,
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

fn text_fragment(t: FragText, owner: usize, by: Point) -> TextFragment {
    TextFragment {
        node: t.node,
        owner,
        rect: shift(t.rect, by),
        text: t.text,
        font: t.font,
        color: t.color,
        decoration: t.decoration,
    }
}

fn emit(frag: Frag<'_>, origin: Point, parent: Option<usize>, tree: &mut PaintableTree,
        stacking_parents: &mut Vec<(usize, u32)>) -> usize {
    let at = Point::new(origin.x + frag.pos.x, origin.y + frag.pos.y);
    let (b, p) = (frag.border, frag.padding);
    let border_box = Rect::new(at.x, at.y, frag.size.width, frag.size.height);
    let padding_box = Rect::new(
        at.x + b.left,
        at.y + b.top,
        (frag.size.width - b.horizontal()).max(0.0),
        (frag.size.height - b.vertical()).max(0.0),
    );
    let content_box = Rect::new(
        padding_box.x + p.left,
        padding_box.y + p.top,
        (padding_box.width - p.horizontal()).max(0.0),
        (padding_box.height - p.vertical()).max(0.0),
    );
    let index = tree.nodes.len();
    if let Some(order) = frag.stacking_parent_order {
        stacking_parents.push((index, order));
    }
    if let Some(id) = frag.id {
        tree.index.entry(id).or_insert(index);
    }
    tree.nodes.push(PaintNode {
        id: frag.id,
        parent,
        children: Vec::new(),
        tree_order: frag.order,
        style: frag.style,
        border_box,
        padding_box,
        content_box,
        overflow_rect: padding_box,
        scroll_offset: Point::ZERO,
        lines: Vec::new(),
        content: frag.content,
        marker: frag.marker.map(|m| text_fragment(m, index, at)),
        stacking_parent: None,
        intrinsic_size: frag.intrinsic_size,
        grid_tracks: frag.grid_tracks,
        collapsed_edges: frag.collapsed_edges.into_iter().map(|mut edge| {
            edge.rect = shift(edge.rect, Point::new(content_box.x, content_box.y));
            edge
        }).collect(),
    });
    let mut map = Vec::with_capacity(frag.children.len());
    for child in frag.children {
        map.push(emit(child, at, Some(index), tree, stacking_parents));
    }
    let mut overflow = padding_box;
    let mut lines = Vec::with_capacity(frag.lines.len());
    for line in frag.lines {
        let rect = shift(line.rect, at);
        overflow = union(overflow, rect);
        let items = line
            .items
            .into_iter()
            .map(|item| match item {
                FragItem::Text(t) => {
                    let owner = t.owner.map_or(index, |o| map[o]);
                    LineItem::Text(text_fragment(t, owner, at))
                }
                FragItem::InlineBox { child, rect } => {
                    LineItem::InlineBox { node: map[child], rect: shift(rect, at) }
                }
                FragItem::Atomic { child } => LineItem::Atomic { node: map[child] },
            })
            .collect();
        lines.push(LineBox { rect, baseline: line.baseline + at.y, items });
    }
    for &c in &map {
        let n = &tree.nodes[c];
        let bs = &n.style.box_style;
        if tree.is_viewport_fixed(c) {
            continue;
        }
        let (clip_x, clip_y) = bs.clip_axes();
        let mut covered = union(n.border_box, n.overflow_rect);
        if clip_x {
            covered.x = n.border_box.x;
            covered.width = n.border_box.width;
        }
        if clip_y {
            covered.y = n.border_box.y;
            covered.height = n.border_box.height;
        }
        overflow = union(overflow, covered);
        if let Some(matrix) = tree.node_transform(c) {
            overflow = union(overflow, bounds(corners(covered).map(|p| map_point(matrix, p))));
        }
    }
    let node = &mut tree.nodes[index];
    node.children = map;
    node.lines = lines;
    node.overflow_rect = overflow;
    index
}

/// Turns the fragment tree into the output tree, in document coordinates.
pub(crate) fn flatten(root: Frag<'_>, viewport: Size) -> PaintableTree {
    let mut tree = PaintableTree::empty(viewport);
    let margin = root.margin;
    let mut stacking_parents = Vec::new();
    emit(root, Point::ZERO, None, &mut tree, &mut stacking_parents);
    if !stacking_parents.is_empty() {
        let mut order_to_idx = HashMap::with_capacity(tree.nodes.len());
        for (i, node) in tree.nodes.iter().enumerate() {
            // An anonymous table continuation can share its ancestor's order.
            order_to_idx.entry(node.tree_order).or_insert(i);
        }
        for (i, order) in stacking_parents {
            tree.nodes[i].stacking_parent = order_to_idx.get(&order).copied();
        }
    }
    if let Some(root) = tree.nodes.first() {
        let extent = union(root.border_box, root.overflow_rect);
        tree.content_size = Size::new(
            extent.right().max(root.border_box.right() + margin.right).max(0.0),
            extent.bottom().max(root.border_box.bottom() + margin.bottom).max(0.0),
        );
    }
    tree
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::Overflow;

    #[test]
    fn overflow_propagates_on_each_visible_axis() {
        for (x, y, expected) in [(Overflow::Clip, Overflow::Visible, Size::new(100., 200.)),
                                 (Overflow::Visible, Overflow::Clip, Size::new(200., 100.))] {
            let style = ComputedStyle::default();
            let mut root = Frag::bare(None, 0, Arc::new(style.clone()));
            let mut leaf = Frag::bare(None, 2, Arc::new(style.clone()));
            let mut clip_style = style;
            (clip_style.box_style.overflow_x, clip_style.box_style.overflow_y) = (x, y);
            let mut clip = Frag::bare(None, 1, Arc::new(clip_style));
            clip.size = Size::new(100., 100.);
            leaf.size = Size::new(200., 200.);
            clip.children.push(leaf);
            root.children.push(clip);
            assert_eq!(flatten(root, Size::ZERO).content_size, expected);
        }
    }
}
