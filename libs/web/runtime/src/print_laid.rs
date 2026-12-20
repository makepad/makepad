#![forbid(unsafe_code)]
//! A printed document laid out for one size of page area: the columns layout made of it, and
//! what each page shows of them.
//!
//! Mostly a page is a column. What may not be broken and is longer than a page makes its column
//! longer: the pages after it show the rest of that column, and the next one starts on the last
//! of them (CSS Fragmentation 3 §4.4).

use super::flow::{monolithic, Mark, PAGES, SPACER};
use makepad_web_css::{ComputedStyle, Float, Overflow, Position, WritingMode};
use makepad_web_layout::{LayoutNodeId, LineItem, PaintContent, PaintNode, PaintableTree};
use makepad_web_paint::{build_display_list_windowed, PaintIndex};
use makepad_web_types::{DisplayList, Point, Rect, Size};
use std::collections::{HashMap, HashSet};

/// How far apart two box edges may be and still count as level, in px.
pub(super) const TOUCHING: f32 = 0.5;

/// More boxes than any document has that only make room. They have the numbers below [`SPACER`].
const SPACERS: u32 = 1 << 20;

fn is_spacer(id: LayoutNodeId) -> bool { id <= SPACER && id.0 > SPACER.0 - SPACERS }

/// Where content is in a layout of the flow: a column, and how far down it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Place { pub column: usize, pub down: f32 }

/// A point of the content, to find it again in another layout.
pub(super) enum Anchor {
    /// The line a text goes on in after so many of its characters that are not spaces.
    Text(LayoutNodeId, usize),
    /// So far into a box.
    Box(LayoutNodeId, f32),
}

/// How far a column goes on below a page.
#[derive(Clone, Copy, Default)]
struct Reach {
    /// What the content after it has to follow.
    flow: f32,
    /// Anything: content does not follow floats and positioned boxes.
    all: f32,
}

/// What a page shows: the part of a column so many pages down from its top.
#[derive(Clone, Copy)]
struct Part { column: usize, down: usize }

pub(super) struct Laid {
    /// Whether nothing was moved down, so that every mark has its page here.
    pub plain: bool,
    pub tree: PaintableTree,
    pub page: Size,
    /// Where each mark came to, `None` for one without a box.
    pub marks: Vec<Option<Place>>,
    /// Positioned boxes in flows of their own with their `z-index`, in painting order.
    pub layers: Vec<(i32, Laid)>,
    /// Whether there are boxes that every page shows.
    fixed: bool,
    /// The first column, and how many there are.
    first: Rect,
    columns: usize,
    pages: Vec<Vec<Part>>,
    /// The page each column starts on.
    starts: Vec<usize>,
    vertical: bool,
    /// The columns' blocks, or lines, run to the left; the columns follow each other upwards.
    leftward: bool,
    upward: bool,
    pitch: f32,
    index: Option<PaintIndex>,
}

impl Laid {
    /// `tree` has its columns in the box `columns`, `pitch` apart.
    pub(super) fn new(tree: PaintableTree, columns: LayoutNodeId, page: Size, mode: WritingMode, pitch: f32, marks: &[Mark]) -> Self {
        let boxes = tree.find(columns).map(|n| n.column_boxes().to_vec()).unwrap_or_default();
        let mut laid = Laid {
            plain: true,
            first: boxes.first().copied().unwrap_or(Rect::new(0.0, 0.0, page.width, page.height)),
            columns: usize::MAX,
            fixed: tree.out_of_flow_nodes.iter().any(|&n| tree.nodes[n].style.box_style.position == Position::Fixed),
            tree, page, pitch,
            vertical: mode.is_vertical(),
            leftward: matches!(mode, WritingMode::VerticalRl | WritingMode::SidewaysRl),
            upward: mode == WritingMode::SidewaysLr,
            marks: Vec::new(), layers: Vec::new(), pages: Vec::new(), starts: Vec::new(), index: None,
        };
        // Columns with nothing in them have no box, but they are pages.
        laid.columns = boxes.last().map_or(0, |&last| laid.along(last).1) + 1;
        while laid.columns > 1 && laid.only_margins(laid.columns - 1) { laid.columns -= 1; }
        laid.marks = laid.places(marks);
        laid
    }

    /// Whether `column` is there only for margins at the end of boxes: a margin ends with the
    /// page (CSS Fragmentation 3 §5.2).
    fn only_margins(&self, column: usize) -> bool {
        self.tree.nodes.iter().filter(|n| n.id.is_none_or(|id| id < PAGES) && self.place(n.border_box).column == column).all(|n| {
            let bs = &n.style.box_style;
            let (length, least, border, padding) = if self.vertical {
                (&bs.width, &bs.limits.min_width, bs.border_width.horizontal(), [&bs.padding.left, &bs.padding.right])
            } else {
                (&bs.height, &bs.limits.min_height, bs.border_width.vertical(), [&bs.padding.top, &bs.padding.bottom])
            };
            n.fragment_index > 0 && n.lines.is_empty() && n.content == PaintContent::Box && in_flow(&n.style)
                && length.is_auto() && least.is_auto() && border == 0.0 && padding.iter().all(|p| p.resolve(self.page.width) == 0.0)
        })
    }

    /// Whether a box is the first thing in one that ends before it does, because that has a
    /// length of its own. The box around every page is one of those; one that repeats its
    /// borders at every break does not count.
    pub(super) fn leads<'a>(&'a self, mut node: &'a PaintNode) -> bool {
        let end = |n: &PaintNode| self.place(n.border_box).down + self.block_size(n.border_box);
        let until = end(node);
        while let Some(outer) = node.parent.map(|p| &self.tree.nodes[p]).filter(|p| p.fragment_index == 0) {
            let (own, top) = (self.place(node.border_box), self.place(outer.content_box));
            if own.column != top.column || own.down > top.down + TOUCHING { return false; }
            let bs = &outer.style.box_style;
            let (length, most) = if self.vertical { (&bs.width, &bs.limits.max_width) } else { (&bs.height, &bs.limits.max_height) };
            if !(length.is_auto() && most.is_auto()) && until > end(outer) + TOUCHING { return !bs.clones_decorations(); }
            node = outer;
        }
        false
    }

    /// The length of a page along its blocks.
    pub(super) fn height(&self) -> f32 { if self.vertical { self.page.width } else { self.page.height } }

    fn block_size(&self, rect: Rect) -> f32 { if self.vertical { rect.width } else { rect.height } }

    /// How far from the top, or the left, of its column a rectangle is along the lines.
    pub(super) fn along(&self, rect: Rect) -> (f32, usize) {
        let first = self.first;
        let along = match (self.vertical, self.upward) {
            (false, _) => rect.x - first.x,
            (true, false) => rect.y - first.y,
            (true, true) => first.y + first.height - (rect.y + rect.height),
        };
        let inline = if self.vertical { self.page.height } else { self.page.width };
        let column = ((along + (self.pitch - inline) / 2.0) / self.pitch).floor().max(0.0) as usize;
        let column = column.min(self.columns - 1);
        let top = self.column_box(column);
        (if self.vertical { rect.y - top.y } else { rect.x - top.x }, column)
    }

    fn column_box(&self, column: usize) -> Rect {
        let Rect { x, y, width, height } = self.first;
        let along = column as f32 * self.pitch;
        match (self.vertical, self.upward) {
            (false, _) => Rect::new(x + along, y, width, height),
            (true, false) => Rect::new(x, y + along, width, height),
            (true, true) => Rect::new(x, y - along, width, height),
        }
    }

    /// The column of a rectangle, and how far down the column (along the block axis) it starts.
    fn place(&self, rect: Rect) -> Place {
        let column = self.along(rect).1;
        let top = self.column_box(column);
        let down = match (self.vertical, self.leftward) {
            (false, _) => rect.y - top.y,
            (true, false) => rect.x - top.x,
            (true, true) => top.x + top.width - (rect.x + rect.width),
        };
        Place { column, down }
    }

    /// Where the first box or line of each mark is.
    fn places(&self, marks: &[Mark]) -> Vec<Option<Place>> {
        let texts: HashMap<LayoutNodeId, usize> = marks.iter().enumerate()
            .flat_map(|(i, m)| m.ids.iter().map(move |id| (*id, i))).collect();
        let mut out: Vec<_> = marks.iter().map(|m| {
            m.ids.iter().find_map(|id| self.tree.find(*id)).map(|n| self.place(n.border_box))
        }).collect();
        if out.iter().all(Option::is_some) { return out; }
        for (id, line, _) in self.texts() {
            let Some(&mark) = texts.get(&id) else { continue };
            if out[mark].is_none() { out[mark] = Some(self.place(line)); }
        }
        out
    }

    /// Every run of text: its text node, its line, and its characters that are not spaces.
    fn texts(&self) -> impl Iterator<Item = (LayoutNodeId, Rect, usize)> + '_ {
        self.tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|line| line.items.iter().filter_map(move |item| match item {
            LineItem::Text(run) => Some((run.node?, line.rect, run.text.chars().filter(|c| !c.is_whitespace()).count())),
            _ => None,
        }))
    }

    /// The last mark at or before the top of `column`.
    pub(super) fn mark_before(&self, column: usize) -> usize {
        self.marks.iter().rposition(|p| p.is_some_and(|p| p.column <= column)).unwrap_or(0)
    }

    /// Where the content a mark starts at `column` is in one of the `others` for areas of size
    /// `page`.
    pub(super) fn in_another(&self, column: usize, page: Size, others: &[Laid]) -> Option<(usize, usize)> {
        let mark = self.mark_before(column);
        self.marks[mark].filter(|p| p.column == column)?;
        others.iter().enumerate().filter(|(_, l)| l.plain && l.page == page).find_map(|(i, l)| Some((i, l.marks[mark]?.column)))
    }

    /// `column`, or the last one when there are not so many.
    pub(super) fn nearest(&self, column: usize) -> usize { column.min(self.columns - 1) }

    /// The content at the top of `column`.
    pub(super) fn top(&self, column: usize) -> Option<Anchor> {
        let mut highest: Option<(f32, LayoutNodeId)> = None;
        for node in self.tree.nodes.iter().filter(|n| in_flow(&n.style)) {
            let Some(id) = node.id.filter(|id| *id < PAGES && !is_spacer(*id)) else { continue };
            let place = self.place(node.border_box);
            // Of the boxes that start together the innermost says most.
            if place.column == column && highest.is_none_or(|(down, _)| place.down < down + TOUCHING) { highest = Some((place.down, id)); }
        }
        let limit = highest.map_or(f32::INFINITY, |(down, _)| down + TOUCHING);
        let line = self.texts().find(|(_, line, _)| { let at = self.place(*line); at.column == column && at.down < limit });
        if let Some((id, ..)) = line { return Some(Anchor::Text(id, self.characters_before(id, column))); }
        let (_, id) = highest?;
        let before = self.tree.nodes.iter().filter(|n| n.id == Some(id) && self.place(n.border_box).column < column);
        Some(Anchor::Box(id, before.map(|n| self.block_size(n.border_box)).sum()))
    }

    /// How many characters of a text come before `column`.
    fn characters_before(&self, text: LayoutNodeId, column: usize) -> usize {
        self.texts().filter(|(id, line, _)| *id == text && self.place(*line).column < column).map(|t| t.2).sum()
    }

    pub(super) fn find(&self, anchor: &Anchor) -> Option<Place> {
        match *anchor {
            Anchor::Text(id, mut skip) => {
                for (_, line, count) in self.texts().filter(|t| t.0 == id) {
                    if count > skip { return Some(self.place(line)); }
                    skip -= count;
                }
                None
            }
            Anchor::Box(id, mut skip) => {
                let mut last = None;
                for node in self.tree.nodes.iter().filter(|n| n.id == Some(id)) {
                    let (place, size) = (self.place(node.border_box), self.block_size(node.border_box));
                    if skip < size || last.is_none() && skip == 0.0 { return Some(Place { down: place.down + skip, ..place }); }
                    skip -= size;
                    last = Some(Place { down: place.down + size, ..place });
                }
                last
            }
        }
    }

    /// How far each column goes on below its page: only what is whole can.
    fn reaches(&self) -> Vec<Reach> {
        let mut out = vec![Reach::default(); self.columns];
        let height = self.height();
        let mut open = vec![(0, true)];
        while let Some((at, follows)) = open.pop() {
            let Some(node) = self.tree.nodes.get(at) else { continue };
            let bs = &node.style.box_style;
            let follows = match bs.position {
                Position::Fixed => continue,
                Position::Absolute => false,
                // Moved, but its place in the flow is where it was.
                Position::Relative if [&bs.pos.inset.top, &bs.pos.inset.right, &bs.pos.inset.bottom, &bs.pos.inset.left].iter().any(|i| !i.is_auto()) => continue,
                _ => follows && bs.float == Float::None,
            };
            let mut note = |rect: Rect| {
                let Place { column, down } = self.place(rect);
                let over = down + self.block_size(rect) - height;
                let reach = &mut out[column];
                reach.all = reach.all.max(over);
                if follows { reach.flow = reach.flow.max(over); }
            };
            if self.is_whole(node) {
                note(node.border_box);
                // Its overflow goes wherever it goes.
                if (bs.overflow_x, bs.overflow_y) == (Overflow::Visible, Overflow::Visible) { note(node.overflow_rect); }
                continue;
            }
            for line in node.lines.iter().filter(|l| self.block_size(l.rect) > height) { note(line.rect); }
            open.extend(node.children.iter().map(|&child| (child, follows)));
        }
        out
    }

    fn is_whole(&self, node: &PaintNode) -> bool {
        !matches!(node.content, PaintContent::Box | PaintContent::Inline) || monolithic(&node.style.box_style)
            || node.style.inherited.writing_mode().is_vertical() != self.vertical
    }

    /// What comes after boxes longer than a page, and the length those have on their last page.
    pub(super) fn after_long_boxes(&self) -> Vec<(LayoutNodeId, f32)> {
        let height = self.height();
        let marked: HashSet<usize> = self.marks.iter().flatten().map(|p| p.column).collect();
        let reaches = self.reaches();
        (1..self.columns).filter(|next| !marked.contains(next)).filter_map(|next| {
            let room = reaches[next - 1].flow.max(0.0) % height;
            if room <= TOUCHING || height - room <= TOUCHING { return None; }
            Some((self.first_new(next)?, room))
        }).collect()
    }

    /// The box or text that starts at the top of `column`.
    fn first_new(&self, column: usize) -> Option<LayoutNodeId> {
        let mut first: Option<(f32, u32, LayoutNodeId)> = None;
        for node in self.tree.nodes.iter().filter(|n| n.fragment_index == 0 && n.content != PaintContent::Inline && in_flow(&n.style)) {
            let Some(id) = node.id.filter(|id| *id < PAGES) else { continue };
            let place = self.place(node.border_box);
            if place.column != column { continue; }
            if first.is_none_or(|(down, order, _)| place.down < down - TOUCHING || place.down < down + TOUCHING && node.tree_order < order) {
                first = Some((place.down, node.tree_order, id));
            }
        }
        let limit = first.map_or(f32::INFINITY, |f| f.0 - TOUCHING);
        let line = self.texts().find(|(_, line, _)| { let at = self.place(*line); at.column == column && at.down < limit });
        match line {
            Some((id, ..)) => (self.characters_before(id, column) == 0).then_some(id),
            None => first.map(|f| f.2).filter(|id| !is_spacer(*id)),
        }
    }

    /// Finds what each page shows.
    pub(super) fn paginate(&mut self) {
        let height = self.height();
        let joined: HashSet<usize> = self.tree.nodes.iter()
            .filter(|n| n.fragment_index == 0 && n.id.is_some_and(|id| id != SPACER && is_spacer(id)))
            .map(|n| self.place(n.border_box).column).collect();
        (self.pages, self.starts) = Default::default();
        let mut page = 0;
        for (column, reach) in self.reaches().into_iter().enumerate() {
            let pages_below = |length: f32| ((length - TOUCHING).max(0.0) / height).ceil() as usize;
            let (flow, all) = (pages_below(reach.flow), pages_below(reach.all));
            if self.pages.len() <= page + all { self.pages.resize_with(page + all + 1, Vec::new); }
            for down in 0..=all { self.pages[page + down].push(Part { column, down }); }
            self.starts.push(page);
            page += flow + usize::from(flow == 0 || !joined.contains(&(column + 1)));
        }
    }

    /// The number of pages.
    pub(super) fn length(&self) -> usize {
        self.layers.iter().map(|l| l.1.pages.len()).fold(self.pages.len(), usize::max)
    }

    /// The column that starts on `page`.
    pub(super) fn start(&self, page: usize) -> Option<usize> { self.starts.binary_search(&page).ok() }

    /// The last column that started by `page`.
    pub(super) fn column(&self, page: usize) -> usize { self.starts.partition_point(|s| *s <= page) - 1 }

    pub(super) fn page_of(&self, column: usize) -> usize { self.starts[column] }

    /// The nodes of each box that is out of the flow of the pages.
    pub(super) fn positioned(&self) -> HashMap<LayoutNodeId, Vec<usize>> {
        let mut out: HashMap<_, Vec<_>> = HashMap::new();
        for &at in &self.tree.out_of_flow_nodes {
            let node = &self.tree.nodes[at];
            let of_page = node.parent.is_some_and(|p| self.tree.nodes[p].id == Some(PAGES));
            if let Some(id) = node.id.filter(|_| of_page) { out.entry(id).or_default().push(at); }
        }
        out
    }

    /// Whether a positioned box, made of `nodes`, has to be broken on its own: because it asks
    /// for breaks (`breaks`), or because the breaks of the content moved or cut it. Then where
    /// it is from the top of the first page, along the lines and down, its size, and whether it
    /// may be broken.
    pub(super) fn needs_own_flow(&self, nodes: &[usize], breaks: bool) -> Option<((f32, f32), Size, bool)> {
        let height = self.height();
        let first = &self.tree.nodes[*nodes.first()?];
        let length: f32 = nodes.iter().map(|&n| self.block_size(self.tree.nodes[n].border_box)).sum();
        let at = self.place(first.border_box);
        let found = self.page_of(at.column) as f32 * height + at.down;
        let bs = &first.style.box_style;
        let (i, m) = (&bs.pos.inset, &bs.margin);
        let (start, end, before, after) = match (self.vertical, self.leftward) {
            (false, _) => (&i.top, &i.bottom, &m.top, &m.bottom),
            (true, false) => (&i.left, &i.right, &m.left, &m.right),
            (true, true) => (&i.right, &i.left, &m.right, &m.left),
        };
        let (start, end) = (start.resolve(height), end.resolve(height));
        let down = match (before.resolve(self.page.width), after.resolve(self.page.width)) {
            (Some(before), _) if start.is_some() => start.map(|v| v + before),
            (_, Some(after)) if start.is_none() => end.map(|v| height - v - after - length),
            _ => None,
        };
        let moved = down.is_some_and(|down| {
            let room = self.block_size(first.border_box) + TOUCHING;
            (down - found).abs() > TOUCHING || nodes.len() > 1 && room < height - at.down
        });
        // Nor is it cut where it may not be.
        let whole = self.is_whole(first);
        if !breaks && !moved && !(whole && nodes.len() > 1) { return None; }
        let size = if self.vertical { Size::new(length, first.border_box.height) } else { Size::new(first.border_box.width, length) };
        Some(((self.along(first.border_box).0, down.unwrap_or(found)), size, !whole))
    }

    /// The point of the layout at the top left of the area of a page that shows `part`.
    fn origin(&self, part: Part) -> Point {
        let (rect, down) = (self.column_box(part.column), part.down as f32 * self.height());
        match (self.vertical, self.leftward) {
            (false, _) => Point::new(rect.x, rect.y + down),
            (true, false) => Point::new(rect.x + down, rect.y),
            (true, true) => Point::new(rect.x + rect.width - self.page.width - down, rect.y),
        }
    }

    /// The first column's corner.
    pub(super) fn first_origin(&self) -> Point { self.origin(Part { column: 0, down: 0 }) }

    /// Whether the pages follow each other along the x axis.
    pub(super) fn vertical(&self) -> bool { self.vertical }

    /// Paints what is on `page`, and for the distance `around` outside it, as one list after
    /// the other in the coordinates of the page area.
    pub(super) fn paint(&mut self, page: usize, around: Size, show: &mut dyn FnMut(&DisplayList)) {
        for (_, layer) in self.layers.iter_mut().filter(|l| l.0 < 0) { layer.paint(page, around, show); }
        // Fixed boxes stay in the window, so they are on every page, also where nothing else is.
        let nothing = self.fixed.then_some(Part { column: self.columns, down: 0 });
        for part in self.pages.get(page).cloned().unwrap_or_else(|| nothing.into_iter().collect()) {
            self.tree.viewport_scroll = self.origin(part);
            let index = self.index.get_or_insert_with(|| PaintIndex::build(&self.tree));
            show(&build_display_list_windowed(&self.tree, index, self.page, around).list);
        }
        for (_, layer) in self.layers.iter_mut().filter(|l| l.0 >= 0) { layer.paint(page, around, show); }
    }
}

fn in_flow(style: &ComputedStyle) -> bool { !matches!(style.box_style.position, Position::Absolute | Position::Fixed) }
