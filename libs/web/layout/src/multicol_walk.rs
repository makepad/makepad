#![forbid(unsafe_code)]

//! Flows that cannot be cut as measured (CSS Fragmentation 3; Flexbox 1 §10, Grid 1 §10,
//! Tables 3 §fragmentation). Side-by-side content (flex and grid items, table cells) fragments
//! on its own in each column, and every `box-decoration-break: clone` fragment holds its
//! block-start and block-end border and padding (CSS Break 4 §box-break).
//!
//! Such a flow is walked in block order into columns of one height: unbreakable boxes and
//! forced breaks move content to the next column, each box grows by the room that adds, and
//! what follows it moves down. The column edges come out of the same walk.
//! `text-box-trim` of a multicol box, or of a box with cloned decorations, trims each column:
//! it takes the half-leading above the line at the top of a column and below a line that only
//! fits without it (CSS Inline 3 §5). A sliced box trimmed itself keeps its broken edges.
//!
//! Cost per walk: `n log n` in the flow's boxes and lines; flows that [`any`] rejects are
//! cut as measured by `slice`. In either writing mode the walker sees logical coordinates.

use crate::align_util::{align_content, justify_content, ContentKw};
use crate::multicol::MAX_COLUMNS;
use crate::multicol_frag::{overflow_extent, starts_monolithic, Axis, Frame};
use crate::paintable::{Frag, FragItem, PaintContent};
use makepad_web_css::{BoxSizing, BreakInside, BreakValue, Clear, ComputedStyle, Display, Float, PropId};
use std::collections::HashMap;

const EPSILON: f32 = 0.01;
/// Positions this close are the same edge of a row.
const SAME_EDGE: f32 = 0.5;

/// An orthogonal box cannot fragment along its inline axis.
fn monolithic(axis: Axis, f: &Frag<'_>) -> bool {
    f.style.inherited.writing_mode().is_vertical() != axis.vertical || crate::multicol_balance::monolithic(f)
}

/// What `text-box-trim` takes off the columns of a flow.
#[derive(Default)]
pub(super) struct Trim {
    /// The multicol box's own (block-start, block-end).
    pub root: (bool, bool),
    /// For each box holding lines, its `text-box-edge` distances over and under the baseline.
    pub edges: HashMap<u32, (f32, f32)>,
}

/// The sides trimmed inside `f`, whose container trims `outer`: a box with cloned decorations
/// trims every column it continues in, a sliced one leaves its broken edges alone.
fn trimmed_inside(f: &Frag<'_>, outer: (bool, bool)) -> (bool, bool) {
    let own = crate::text_box_trim::sides(&f.style);
    if f.style.box_style.clones_decorations() { (outer.0 || own.0, outer.1 || own.1) }
    else { (outer.0 && !own.0, outer.1 && !own.1) }
}

impl Trim {
    /// What a flow needs for the trimming of a multicol box styled with `root` sides;
    /// `edges` gives a style's `text-box-edge` distances. Empty when nothing repeats.
    pub fn of(flow: &Frag<'_>, root: (bool, bool), edges: &mut dyn FnMut(&ComputedStyle) -> (f32, f32)) -> Self {
        fn repeats(f: &Frag<'_>) -> bool {
            trimmed_inside(f, (false, false)) != (false, false) || f.children.iter().any(repeats)
        }
        fn collect(f: &Frag<'_>, edges: &mut dyn FnMut(&ComputedStyle) -> (f32, f32), out: &mut HashMap<u32, (f32, f32)>) {
            if !f.lines.is_empty() { out.insert(f.order, edges(&f.style)); }
            for c in &f.children { collect(c, edges, out) }
        }
        let mut trim = Trim { root, edges: HashMap::new() };
        if root != (false, false) || repeats(flow) { collect(flow, edges, &mut trim.edges) }
        trim
    }

    pub fn is_empty(&self) -> bool { self.edges.is_empty() }
}

/// How the items of a box follow one another.
#[derive(Clone, Copy, PartialEq)]
enum Flow {
    /// Block flow.
    Block,
    /// Rows of items side by side: a flex row, a grid, a table and its parts.
    Rows,
    /// The flex lines of a column flex box, or the column lanes of a grid-lanes box, each
    /// a flow of its own.
    Lines,
}

fn flow_of(f: &Frag<'_>) -> Flow {
    let bs = &f.style.box_style;
    // Lanes that run down the block axis break on their own; row lanes break by row.
    if crate::grid::lanes::axis(bs) == Some(0) { return Flow::Lines }
    match bs.display {
        Display::Flex | Display::InlineFlex if !bs.flex_direction.is_row() => Flow::Lines,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid | Display::Table
        | Display::InlineTable | Display::TableRowGroup | Display::TableHeaderGroup
        | Display::TableFooterGroup | Display::TableRow => Flow::Rows,
        _ => Flow::Block,
    }
}

fn grid_gutter(f: &Frag<'_>) -> Option<f32> {
    let tracks = f.grid_abspos.as_ref()?;
    if tracks.vertical.is_some() || tracks.y_start.len() < 2 { return None }
    let gap = tracks.y_start[1] - tracks.y_end[0];
    (gap > 0.).then_some(gap)
}

/// Whether `f` is a flex box whose main or cross axis in block flow hands free space out
/// between its items or lines.
fn distributes(f: &Frag<'_>, flow: Flow) -> bool {
    let bs = &f.style.box_style;
    if !matches!(bs.display, Display::Flex | Display::InlineFlex) { return false }
    let along = if flow == Flow::Lines { justify_content(bs) } else { align_content(bs) };
    matches!(along.kw, ContentKw::SpaceBetween | ContentKw::SpaceAround | ContentKw::SpaceEvenly)
}

/// Whether the in-flow content of `f` runs past the block size the box is held to: it goes
/// on in a parallel flow, beside what follows `f` (CSS Break 3 §2).
fn overflowing(axis: Axis, f: &Frag<'_>) -> bool {
    let bs = &f.style.box_style;
    let (size, _, max) = axis.block_sizes(bs);
    if !matches!(bs.display, Display::Block | Display::FlowRoot | Display::ListItem | Display::Flex)
        || !(axis.definite(f) || !size.is_auto() || !max.is_auto()) { return false }
    let end = f.size.height - f.border.bottom - f.padding.bottom + SAME_EDGE;
    inflow(f).any(|c| c.style.box_style.float == Float::None && c.pos.y + c.size.height > end)
        || f.lines.last().is_some_and(|l| l.rect.y + l.rect.height > end)
}

/// Whether out-of-flow boxes are placed in `f`: they take columns their multicol box does
/// not count in its own height.
pub(super) fn positioned(f: &Frag<'_>) -> bool {
    f.children.iter().any(|c| c.style.is_out_of_flow() || positioned(c))
}

fn column_part(f: &Frag<'_>) -> bool {
    matches!(f.style.box_style.display, Display::TableColumn | Display::TableColumnGroup)
}

/// Whether `f` grows by the decorations each column repeats. A specified height that counts
/// them (`border-box`), or that the content already overflows, is left to the slicer.
fn stretches(axis: Axis, f: &Frag<'_>) -> bool {
    let end = f.size.height - f.border.bottom - f.padding.bottom + 0.5;
    f.style.box_style.clones_decorations()
        && !(axis.definite(f) && (f.style.box_style.limits.box_sizing == BoxSizing::BorderBox
            || f.children.iter().any(|c| !c.style.is_out_of_flow() && c.pos.y + c.size.height > end)))
}

/// Whether `f` has to be walked: some box in it needs room for cloned decorations, has
/// content side by side, (with `floats`, in columns of a given height) is a float, or (with
/// `nested`) is a multicol box to set again.
pub(super) fn any(f: &Frag<'_>, nested: bool, floats: bool) -> bool {
    fn floated(f: &Frag<'_>) -> bool {
        f.style.box_style.float != Float::None || f.children.iter().any(floated)
    }
    fn needs(axis: Axis, f: &Frag<'_>, nested: bool, floats: bool, parallel: bool) -> bool {
        (!axis.vertical && stretches(axis, f)) || (!monolithic(axis, f) && nested && restartable(f))
            || (!monolithic(axis, f) && f.column_boxes.is_empty()
                && ((flow_of(f) != Flow::Block && (!f.children.is_empty() || grid_gutter(f).is_some())) || (parallel && overflowing(axis, f))
                    || f.children.iter().any(|c| (floats && c.style.box_style.float != Float::None)
                        || (axis.block(c.size) == 0.0 && c.style.box_style.multicol().is_some_and(|p| forced(p.break_after)))
                        || needs(axis, c, nested, floats, parallel))))
    }
    let axis = Axis::new(&f.style);
    let floats = !axis.vertical && floats && stacked_floats(f);
    // Floats sit beside what follows them: a flow with floats the walk cannot set side by
    // side is not walked for its parallel flows alone.
    needs(axis, f, nested, floats, !axis.vertical && (floats || !floated(f)))
}

/// Whether every float in `f` stands alone among blocks: none beside lines, whose wrapping
/// the walk cannot redo, and no two beside each other.
fn stacked_floats(f: &Frag<'_>) -> bool {
    let mut end = f32::NEG_INFINITY;
    for c in &f.children {
        if c.style.box_style.float != Float::None {
            if !f.lines.is_empty() || c.pos.y < end - SAME_EDGE { return false }
            end = c.pos.y + c.size.height;
        }
    }
    f.children.iter().all(stacked_floats)
}

/// Whether the in-flow content of `f` runs past its given height: it goes on beside what
/// follows `f`, in a flow of its own (CSS Break 3 §2 parallel fragmentation flows).
/// Whether a break in `f` can fall in the margin before a box, which drops the margin
/// (CSS Break 3 §5.2): between two boxes, or in a margin taller than a `column`. Only for
/// block flows with nothing floated, positioned or avoiding a break: those are cut as measured.
pub(super) fn truncates_margins(f: &Frag<'_>, column: f32) -> bool {
    fn visit(f: &Frag<'_>, column: f32, later: &mut bool) -> bool {
        if !f.abs.is_empty() { return false }
        let mut follows = false;
        for c in &f.children {
            if c.style.is_out_of_flow() || c.style.box_style.float != Float::None || avoids_any(c) { return false }
            *later |= (follows && start_margin(c) > 0.0) || end_margin(c) > 0.0 || start_margin(c) > column;
            follows = true;
            if !visit(c, column, later) { return false }
        }
        true
    }
    let mut later = false;
    visit(f, column, &mut later) && later
}

fn avoids_any(f: &Frag<'_>) -> bool {
    f.style.box_style.multicol().is_some_and(|m| avoided(m.break_before) || avoided(m.break_after)
        || matches!(m.break_inside, BreakInside::Avoid | BreakInside::AvoidColumn))
}

/// The margin before `f`, with those of its content that collapse through its start edge.
fn start_margin(f: &Frag<'_>) -> f32 {
    f.margin.top.max(f.mt.value())
}

/// The margin after `f`, likewise.
fn end_margin(f: &Frag<'_>) -> f32 {
    f.margin.bottom.max(f.mb.value())
}

/// Whether `f` is a multicol box whose rows of columns can start again in later columns.
/// One with spanners, which carry their own breaks, fragments as a block flow.
fn restartable(f: &Frag<'_>) -> bool {
    !f.column_boxes.is_empty() && f.style.box_style.display != Display::TableCell && !f.children.iter().any(|c| c.style.box_style.ext.as_deref()
        .is_some_and(|e| e.extra(PropId::ColumnSpan) == Some("all")))
}

fn avoids_inside(f: &Frag<'_>) -> bool {
    let avoid = |f: &Frag<'_>| f.style.box_style.multicol()
        .is_some_and(|m| matches!(m.break_inside, BreakInside::Avoid | BreakInside::AvoidColumn));
    // A row moves as a whole when one of its cells must not break.
    avoid(f) || (f.style.box_style.display == Display::TableRow && f.children.iter().any(avoid))
}

/// Whether a break value chosen by `wanted` comes before (`end`: after) `f`, on it or
/// propagated from the content at that edge (CSS Break 3 §3.1).
fn edge_break(axis: Axis, f: &Frag<'_>, end: bool, wanted: fn(BreakValue) -> bool) -> bool {
    if f.style.is_out_of_flow() { return false }
    if f.style.box_style.multicol().is_some_and(|m| wanted(if end { m.break_after } else { m.break_before })) {
        return true;
    }
    if monolithic(axis, f) || !f.lines.is_empty() { return false }
    // The items of a last row share their block start, not their block end.
    let rows = flow_of(f) == Flow::Rows;
    let edge = |c: &Frag<'_>| if !end { c.pos.y } else if rows { -c.pos.y } else { -(c.pos.y + c.size.height) };
    let outermost = inflow(f).map(edge).fold(f32::INFINITY, f32::min);
    inflow(f).any(|c| edge(c) <= outermost + SAME_EDGE && edge_break(axis, c, end, wanted))
}

fn unbreakable(axis: Axis, f: &Frag<'_>) -> bool {
    monolithic(axis, f) || avoids_inside(f)
}

/// A box with nothing in it, which can be cut anywhere.
fn divisible(axis: Axis, f: &Frag<'_>) -> bool {
    !unbreakable(axis, f) && f.lines.is_empty() && inflow(f).next().is_none()
}

fn forced(value: BreakValue) -> bool {
    matches!(value, BreakValue::Always | BreakValue::All | BreakValue::Column)
}

fn avoided(value: BreakValue) -> bool {
    matches!(value, BreakValue::Avoid | BreakValue::AvoidColumn)
}

fn inflow<'f, 'a>(f: &'f Frag<'a>) -> impl Iterator<Item = &'f Frag<'a>> {
    f.children.iter().filter(|c| !c.style.is_out_of_flow() && !column_part(c) && c.content != PaintContent::Inline)
}

/// Whether `f` moves to another column as one piece: it must not break, or is one row of
/// boxes that offer no break.
fn whole(axis: Axis, f: &Frag<'_>) -> bool {
    // What follows a box cannot be kept with content that overflows it.
    if monolithic(axis, f) || avoids_inside(f) || overflowing(axis, f) { return true }
    if restartable(f) { return false }
    let top = inflow(f).map(|c| c.pos.y).next();
    f.lines.is_empty() && inflow(f).all(|c| Some(c.pos.y) == top && whole(axis, c))
}

/// Where the first piece of `f` that does not break ends, from its block-start edge.
fn first_piece(axis: Axis, f: &Frag<'_>) -> f32 {
    if monolithic(axis, f) || avoids_inside(f) { return f.size.height }
    if restartable(f) { return 0.0 }
    if let Some(line) = f.lines.first() { return line.rect.y + line.rect.height }
    inflow(f).next().map_or(f.size.height, |c| c.pos.y + first_piece(axis, c))
}

/// How far content that cannot be cut reaches from the block-start edge of `f`; boxes with
/// nothing unbreakable at their start give 0. Break avoidance gives way in a box taller
/// than a `column`.
fn held(axis: Axis, f: &Frag<'_>, column: f32) -> f32 {
    if monolithic(axis, f) || (avoids_inside(f) && f.size.height <= column) { return f.size.height }
    if let Some(first) = f.lines.first() {
        // Too few lines for both `orphans` and `widows`: none of them is left alone.
        let inherited = &f.style.inherited;
        let needed = (inherited.orphans_widows(false) + inherited.orphans_widows(true)) as usize;
        let line = if f.lines.len() < needed { &f.lines[f.lines.len() - 1] } else { first };
        let end = line.rect.y + line.rect.height;
        return if end <= column { end } else { first.rect.y + first.rect.height };
    }
    inflow(f).next().map_or(0.0, |c| match held(axis, c, column) {
        0.0 => 0.0,
        reach => c.pos.y + reach,
    })
}

/// The room `f` needs where it starts: all of a box that moves whole, else down to the end of
/// the first line at its content edge. `None` when a break can follow its block-start edge
/// (CSS Break 3 §4.1, class C).
fn leading(axis: Axis, f: &Frag<'_>) -> Option<f32> {
    // Lines overflowing a box take it along when they are too few to be parted: no break
    // falls between its start edge and them.
    if overflowing(axis, f) && !f.lines.is_empty() && !monolithic(axis, f) { return Some(held(axis, f, f32::MAX)) }
    // Monolithic content that overflows a box does not move it.
    let lead = leading_content(axis, f);
    if overflowing(axis, f) && starts_monolithic(f) { lead.map(|l| l.min(f.size.height)) } else { lead }
}

fn leading_content(axis: Axis, f: &Frag<'_>) -> Option<f32> {
    if monolithic(axis, f) || avoids_inside(f) { return Some(f.size.height) }
    if restartable(f) { return None }
    let edge = f.border.top + f.padding.top + SAME_EDGE;
    if let Some(line) = f.lines.first() {
        return (line.rect.y <= edge).then_some(line.rect.y + line.rect.height);
    }
    // A float breaks on its own: it does not hold the box's start to its column.
    inflow(f).filter(|c| c.pos.y <= edge && c.style.box_style.float == Float::None)
        .filter_map(|c| leading(axis, c).map(|l| c.pos.y + l)).reduce(f32::max)
}

/// The position of the walk: `y` in the new flow, within the column that starts at `column`.
#[derive(Clone, Copy)]
struct At {
    column: f32,
    y: f32,
}

impl At {
    fn max(self, other: At) -> At {
        if other.y > self.y || (other.y == self.y && other.column > self.column) { other } else { self }
    }
}

/// A float that was pushed on to a later column: it leaves the room before it to the
/// content that follows (CSS Break 3 §2, a parallel flow).
#[derive(Clone, Copy)]
struct Pushed {
    side: Float,
    /// Its measured block edges.
    top: f32,
    bottom: f32,
    /// The measured inline edges of its margin box.
    left: f32,
    right: f32,
    /// Where it was walked to.
    start: f32,
    end: At,
}

/// Whether `f` is set beside floats or below them, never under them (CSS 2.1 §9.5).
fn avoids_floats(f: &Frag<'_>) -> bool {
    let bs = &f.style.box_style;
    matches!(bs.display, Display::FlowRoot | Display::Flex | Display::Grid | Display::Table)
        || bs.is_scroll_container() || bs.has_layout_containment()
}

fn clears(clear: Clear, side: Float) -> bool {
    matches!((clear, side), (Clear::Both, _) | (Clear::Left, Float::Left) | (Clear::Right, Float::Right))
}

/// A line or an in-flow child of a box, with its measured block extent.
#[derive(Clone, Copy)]
struct Item {
    top: f32,
    bottom: f32,
    child: bool,
    empty_track: bool,
    /// Descendants share their row with another independent flow.
    parallel: bool,
    index: usize,
    /// The flex line it follows the others of.
    lane: usize,
    /// The room that has to be left where this item starts: orphans, widows, or what
    /// break avoidance holds together.
    keep: f32,
    /// The room a child needs after its end, for what has to follow it without a break.
    tail: f32,
    break_before: bool,
    break_after: bool,
    /// Top of the fragmentainer to which the row's start was deferred.
    deferred: f32,
    /// A child's placed block-start and block-end edges.
    placed: (f32, At),
}

/// Where the content that a lane's next item follows ends: measured, and as walked.
struct Frontier {
    old: f32,
    new: At,
    /// The block-end margin of what ends at `old`.
    margin: f32,
    /// Some item precedes, so a forced break here separates two boxes.
    follows: bool,
    /// Column where an item with a size of its own last ended.
    filled: Option<f32>,
    forced: bool,
    /// Items placed whose measured end no later item has reached yet.
    open: Vec<usize>,
}

/// Sets a nested multicol box again in the room left of its column and in the columns after
/// it, given as `(f, first, rest)` content heights. Returns whether it did.
pub(super) type Nest<'w, 'a> = &'w mut dyn FnMut(&mut Frag<'a>, f32, f32) -> bool;

struct Walk<'t, 'w, 'a> {
    axis: Axis,
    trim: &'t Trim,
    /// The (block-start, block-end) trimming in force.
    sides: (bool, bool),
    /// No box of the flow has been entered yet.
    root: bool,
    /// The column that starts with an empty box, which keeps the first line untrimmed.
    barrier: Option<f32>,
    nest: Option<Nest<'w, 'a>>,
    height: f32,
    /// Block-start and block-end decorations of the cloned boxes that are open.
    open: (f32, f32),
    /// Move the boxes, not only measure.
    apply: bool,
    /// An unbreakable run did not fit its column.
    overflow: bool,
    /// The furthest block position any box reaches.
    reached: f32,
    /// Ends of columns lengthened by indivisible content, keyed by their exact start.
    tall: HashMap<u32, f32>,
    /// The longest unbreakable run.
    longest: f32,
    /// The [`Item::tail`] of the child being placed.
    tail: f32,
    /// The child being placed starts a parallel flow, so no break comes before it: the
    /// block-end edge of the box it overflows.
    leads: Option<f32>,
    /// Boxes a negative margin draws above their column's top, as `(order, column start)`.
    raised: Vec<(u32, f32)>,
    /// The block range a pushed float takes from the box being placed beside it.
    excluded: Option<(f32, f32)>,
}

impl<'a> Walk<'_, '_, 'a> {
    fn top(&self, column: f32) -> f32 {
        column + self.open.0
    }

    fn column_end(&self, column: f32) -> f32 {
        self.tall.get(&column.to_bits()).copied().unwrap_or(column + self.height)
    }

    fn extend_column(&mut self, column: f32, end: f32) {
        if end > column + self.height {
            self.tall.entry(column.to_bits()).and_modify(|v| *v = v.max(end)).or_insert(end);
        }
    }

    /// Where the content of this column ends; decorations taller than a column still leave
    /// a pixel so the flow advances.
    fn limit(&self, at: At) -> f32 {
        (self.column_end(at.column) - self.open.1).max(self.top(at.column) + 1.0)
    }

    fn next_column(&mut self, at: &mut At) {
        at.column = self.column_end(at.column);
        at.y = self.top(at.column);
        self.extend_column(at.column, at.y + 1.0 + self.open.1);
    }

    /// Moves past the room a float takes, when `at` is inside it.
    fn pass_float(&mut self, at: &mut At) {
        let Some((from, to)) = self.excluded else { return };
        if at.y < from - EPSILON || at.y >= to - EPSILON { return }
        while self.column_end(at.column) <= to + EPSILON {
            self.next_column(at);
        }
        at.y = at.y.max(to);
    }

    /// Moves on by `length` of divisible space.
    fn space(&mut self, at: &mut At, mut length: f32) {
        if length <= 0.0 {
            at.y += length;
            return;
        }
        loop {
            self.pass_float(at);
            let limit = self.limit(*at);
            let stop = self.excluded.map(|e| e.0).filter(|from| *from > at.y + EPSILON).map_or(limit, |from| from.min(limit));
            if at.y + length <= stop + EPSILON { break }
            length -= (stop - at.y).max(0.0);
            if stop < limit { at.y = stop } else { self.next_column(at) }
        }
        at.y += length;
    }

    /// Moves to where an unbreakable run of `length` starts.
    fn fit(&mut self, at: &mut At, length: f32) {
        self.longest = self.longest.max(length);
        self.pass_float(at);
        if let Some((from, _)) = self.excluded.filter(|e| at.y < e.0 && at.y + length > e.0 + EPSILON) {
            at.y = from;
            self.pass_float(at);
        }
        if at.y + length > self.limit(*at) + EPSILON && at.y > self.top(at.column) + EPSILON {
            self.next_column(at);
        }
        if at.y + length > self.limit(*at) + EPSILON {
            // A run taller than its column is not sliced: the column lasts as long as it does.
            self.overflow = true;
            let end = at.y + length + self.open.1;
            self.extend_column(at.column, end);
        }
    }

    /// The half-leading `text-box-trim` can take off the start and the end of a line of `f`.
    fn half_leading(&self, f: &Frag<'_>, line: usize) -> (f32, f32) {
        let Some(&(over, under)) = self.trim.edges.get(&f.order) else { return (0.0, 0.0) };
        let line = &f.lines[line];
        (if self.sides.0 { line.baseline - over - line.rect.y } else { 0.0 },
         if self.sides.1 { (line.rect.y + line.rect.height - line.baseline - under).max(0.0) } else { 0.0 })
    }

    fn at_top(&self, at: At) -> bool {
        at.y <= self.top(at.column) + EPSILON
    }

    /// The lines and block-level in-flow children of `f` in block order.
    fn items(&self, f: &Frag<'_>, flow: Flow) -> Vec<Item> {
        let in_line = crate::multicol_frag::line_children(f);
        let item = |top: f32, bottom: f32, child: bool, index: usize| Item {
            top, bottom, child, empty_track: false, parallel: false, index, lane: 0, keep: 0.0, tail: 0.0,
            break_before: false, break_after: false, deferred: f32::NEG_INFINITY,
            placed: (0.0, At { column: 0.0, y: 0.0 }),
        };
        let mut items: Vec<_> = f.lines.iter().enumerate()
            .map(|(i, l)| item(l.rect.y, l.rect.y + l.rect.height, false, i)).collect();
        self.keep_lines(f, &mut items);
        items.extend(f.children.iter().enumerate()
            .filter(|(i, c)| !in_line[*i] && !c.style.is_out_of_flow() && !column_part(c) && c.content != PaintContent::Inline)
            .map(|(i, c)| Item {
                break_before: edge_break(self.axis, c, false, forced), break_after: edge_break(self.axis, c, true, forced),
                ..item(c.pos.y, c.pos.y + c.size.height, true, i)
            }));
        // An empty row can precede a forced break even with no gutter.
        // Its used edges also let a break discard an adjacent gutter.
        if let Some(tracks) = f.grid_abspos.as_ref().filter(|g| flow == Flow::Rows && g.vertical.is_none()
            && (grid_gutter(f).is_some() || items.iter().any(|i| i.break_before))) {
            let origin = f.border.top + f.padding.top;
            let mut occupied = vec![false; tracks.y_start.len()];
            for it in &items {
                let row = tracks.y_start.partition_point(|&y| origin + y <= it.top + SAME_EDGE);
                if row > 0 { occupied[row-1] = true; }
            }
            for (i, filled) in occupied.into_iter().enumerate() {
                if !filled {
                    let top = origin + tracks.y_start[i];
                    let bottom = origin + tracks.y_end[i];
                    items.push(Item { empty_track: true, ..item(top, bottom, false, i) });
                }
            }
        }
        if flow == Flow::Lines {
            // Flex lines sit side by side along the inline axis.
            let span = |it: &Item| {
                let c = &f.children[it.index];
                (c.pos.x - c.margin.left, c.pos.x + c.size.width + c.margin.right)
            };
            let mut order: Vec<usize> = (0..items.len()).filter(|&i| items[i].child).collect();
            order.sort_by(|&a, &b| span(&items[a]).0.total_cmp(&span(&items[b]).0));
            let (mut lane, mut end) = (0, f32::NEG_INFINITY);
            for i in order {
                let (lo, hi) = span(&items[i]);
                if lo >= end - SAME_EDGE && end > f32::NEG_INFINITY { lane += 1 }
                end = end.max(hi);
                items[i].lane = lane;
            }
        }
        items.sort_by(|a, b| a.top.total_cmp(&b.top));
        // A forced break beside one item of a row is one beside the row (Flexbox 1 §10).
        if flow == Flow::Rows {
            let mut start = 0;
            while start < items.len() {
                let end = start + items[start..].partition_point(|i| i.top <= items[start].top + SAME_EDGE);
                let row = &mut items[start..end];
                let (before, after) = (row.iter().any(|i| i.break_before), row.iter().any(|i| i.break_after));
                let parallel = row.iter().filter(|i| i.child).count() > 1;
                for i in row {
                    i.parallel = parallel;
                    (i.break_before, i.break_after) = (before, after);
                }
                start = end;
            }
        }
        self.keep_together(f, flow, &mut items);
        items
    }

    /// Where a break is to be avoided between two boxes and the first is one piece, the room
    /// it needs reaches into the second (CSS Break 3 §4.4).
    fn keep_together(&self, f: &Frag<'_>, flow: Flow, items: &mut [Item]) {
        for i in (0..items.len()).rev() {
            let item = items[i];
            if !item.child { continue }
            let from = i + 1 + items[i + 1..].partition_point(|n| n.top < item.bottom - SAME_EDGE);
            let Some(found) = items[from..].iter().position(|n| n.child && n.lane == item.lane) else { continue };
            let next = items[from + found];
            // The items of a row avoid a break together.
            let row = |at: usize| {
                if flow != Flow::Rows { return at..at + 1 }
                let top = items[at].top;
                items.partition_point(|n| n.top < top - SAME_EDGE)..items.partition_point(|n| n.top <= top + SAME_EDGE)
            };
            let avoids = |at: usize, end: bool| items[row(at)].iter()
                .any(|n| n.child && edge_break(self.axis, &f.children[n.index], end, avoided));
            if !avoids(i, true) && !avoids(from + found, false) { continue }
            // A box that can break keeps its last piece with what follows: of a row, the
            // longest first piece of its items. An empty box can be cut anywhere, but an
            // item of a row stays whole where a column holds it.
            let need = items[row(from + found)].iter().filter(|n| n.child).fold(0.0f32, |need, n| {
                let c = &f.children[n.index];
                let cut = divisible(self.axis, c) && (flow != Flow::Rows || c.size.height > self.height);
                let piece = if cut { 1.0 } else { first_piece(self.axis, c) };
                need.max(n.keep).max(piece)
            });
            if !whole(self.axis, &f.children[item.index]) {
                items[i].tail = next.top + need - item.bottom;
                continue;
            }
            let reach = next.top + need - item.top;
            if reach <= self.height { items[i].keep = reach }
        }
        if flow != Flow::Rows { return }
        // An item that must not break takes its row with it.
        for item in items.iter_mut().filter(|i| i.child) {
            let c = &f.children[item.index];
            let size = item.bottom - item.top;
            if (monolithic(self.axis, c) || avoids_inside(c)) && (size <= self.height || f.grid_abspos.is_some()) {
                item.keep = item.keep.max(size.min(self.height));
            }
        }
        let mut start = 0;
        while start < items.len() {
            let end = start + items[start..].partition_point(|i| i.top <= items[start].top + SAME_EDGE);
            let keep = items[start..end].iter().filter(|i| i.child).fold(0.0f32, |k, i| k.max(i.keep));
            for i in items[start..end].iter_mut().filter(|i| i.child) { i.keep = keep }
            start = end;
        }
    }

    /// Sets how much of the lines of `f` moves with each, so that `orphans` lines stay at the
    /// start of the box and `widows` at its end. Lines longer than a column break freely.
    fn keep_lines(&self, f: &Frag<'_>, lines: &mut [Item]) {
        let n = lines.len();
        if n == 0 { return }
        let inherited = &f.style.inherited;
        let limit = |id| (inherited.orphans_widows(id == PropId::Widows) as usize).max(1);
        let (orphans, widows) = (limit(PropId::Orphans).min(n), limit(PropId::Widows).min(n));
        // There is no break between the last line and the block-end border and padding.
        let after = if f.style.box_style.clones_decorations() { 0.0 } else { f.border.bottom + f.padding.bottom };
        let after = if (f.size.height - after - lines[n - 1].bottom).abs() <= SAME_EDGE { after } else { 0.0 };
        let mut group = |from: usize, to: usize| {
            let length = lines[to - 1].bottom - lines[from].top + if to == n { after } else { 0.0 };
            if length <= self.height { lines[from].keep = length }
        };
        if orphans > n - widows {
            group(0, n);
        } else {
            group(0, orphans);
            group(n - widows, n);
        }
    }

    /// Places `f`, whose block-start edge comes at `at`, and leaves `at` at its block-end
    /// edge. Returns where the block-start edge went.
    fn place(&mut self, f: &mut Frag<'a>, at: &mut At, parallel_flow: bool, grow_flex: bool) -> f32 {
        let is_root = std::mem::take(&mut self.root);
        let size = f.size.height;
        let tail = std::mem::take(&mut self.tail);
        let leads = std::mem::take(&mut self.leads);
        // A monolithic box too tall for even an empty fragmentainer
        // overflows that fragmentainer. Its next sibling can resume in the
        // next column, without moving the cuts in any parallel flow.
        if parallel_flow && size > self.height + EPSILON && monolithic(self.axis, f) {
            if !self.at_top(*at) && (leads.is_none() || at.y >= self.limit(*at) - EPSILON) {
                self.next_column(at);
            }
            if self.apply { f.keeps_column = true }
            self.overflow = true;
            self.longest = self.longest.max(size);
            let start = at.y;
            at.y = self.limit(*at);
            self.reached = self.reached.max(at.y);
            return start;
        }
        // Unbreakable content no break can precede stays, and overflows its column.
        if let Some(held_to) = leads {
            if monolithic(self.axis, f) && at.y < self.limit(*at) - EPSILON && at.y + size > self.limit(*at) + EPSILON {
                if self.apply { f.keeps_column = true }
                // The box it overflows is not cut short of its own end.
                let end = held_to.min(at.y + size) + self.open.1;
                if end > self.column_end(at.column) + EPSILON {
                    self.extend_column(at.column, end);
                }
                let start = at.y;
                at.y += size;
                self.reached = self.reached.max(self.column_end(at.column));
                return start;
            }
        }
        let avoid = avoids_inside(f);
        // Break avoidance gives way in a box taller than a column.
        if monolithic(self.axis, f) || (avoid && size <= self.height) {
            self.fit(at, size);
            let start = at.y;
            at.y += size;
            self.reached = self.reached.max(at.y);
            return start;
        }
        self.overflow |= avoid;
        // Avoidance that no column can honour still starts the box at the top of one.
        if avoid && at.y > self.top(at.column) + EPSILON {
            self.next_column(at);
        }
        // The columns of a nested multicol sit side by side: it continues row by row, not as
        // a block flow.
        if restartable(f) && !stretches(self.axis, f) {
            return self.place_columns(f, at);
        }
        let (before, after) = (f.border.top + f.padding.top, f.border.bottom + f.padding.bottom);
        let cloned = stretches(self.axis, f);
        // A box begins in a column with room for its first piece.
        if let Some(lead) = leading(self.axis, f).filter(|l| *l <= self.height && leads.is_none()) {
            self.fit(at, lead);
        }
        if at.y + if cloned { before + after } else { 0.0 } >= self.limit(*at) - EPSILON && at.y > self.top(at.column) + EPSILON
            && size > 0.0
        {
            self.next_column(at);
        }
        let (start, from) = (at.y, *at);
        if cloned {
            at.y += before;
            self.open.0 += before;
            self.open.1 += after;
            // Even an empty fragmentainer must admit a pixel of content
            // between the decorations before advancing to the next one.
            self.extend_column(at.column, at.y + 1.0 + self.open.1);
        } else {
            self.space(at, before);
        }

        let flow = flow_of(f);
        // Overflow that is clipped away takes no columns.
        let clip = crate::multicol_frag::clips_block(f, self.axis).then_some(self.reached);
        let row_gap = match f.style.box_style.display {
            Display::Table | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup =>
                (if self.axis.vertical { f.style.inherited.border_spacing_h } else { f.style.inherited.border_spacing_v }).max(0.0),
            _ if flow == Flow::Block => 0.0,
            _ => grid_gutter(f).unwrap_or_else(|| f.style.box_style.limits.row_gap.resolve(0.0).max(0.0)),
        };
        let mut items = self.items(f, flow);
        // Floats that stick out of the box are not its content.
        let content = items.iter()
            .filter(|i| !(i.child && f.children[i.index].style.box_style.float != Float::None && i.bottom > size + SAME_EDGE))
            .fold(before, |end, i| end.max(i.bottom));
        // What has to follow this box, and its own block-end border and padding where the
        // content reaches them, move with the items at its end: no break falls between.
        let flush = !cloned && after > 0.0 && (size - after - content).abs() <= SAME_EDGE;
        if tail > 0.0 || flush {
            for item in items.iter_mut().filter(|i| i.bottom >= content - SAME_EDGE) {
                let end = size - item.bottom + tail;
                if item.child && !whole(self.axis, &f.children[item.index]) {
                    item.tail = item.tail.max(end);
                // Without a box to follow, only what cannot be cut moves for the edge
                // alone; `keep_lines` has done so for lines.
                } else if (tail > 0.0 || item.child && unbreakable(self.axis, &f.children[item.index]))
                    && item.bottom - item.top + end <= self.height
                {
                    item.keep = item.keep.max(item.bottom - item.top + end);
                }
            }
        }
        let lanes = items.iter().map(|i| i.lane + 1).max().unwrap_or(1);
        let mut frontiers: Vec<Frontier> = (0..lanes)
            .map(|_| Frontier { old: before, new: *at, margin: 0.0, follows: false, filled: None, forced: false, open: Vec::new() })
            .collect();
        let mut moved = vec![false; f.children.len()];
        let mut pushed: Vec<Pushed> = Vec::new();
        let mut end = *at;
        // A table header or footer that repeats keeps its room in every column.
        let (mut header, mut footer) = if f.style.box_style.display == Display::Table {
            (self.repeated(f, Display::TableHeaderGroup), self.repeated(f, Display::TableFooterGroup))
        } else {
            (None, None)
        };
        let distributed = distributes(f, flow);
        let bs = &f.style.box_style;
        let (block_size, _, max_block) = self.axis.block_sizes(bs);
        let auto_column = flow == Flow::Lines && matches!(bs.display, Display::Flex | Display::InlineFlex)
            && block_size.is_auto() && max_block.is_auto();
        let mut dropped_gaps = if self.apply && !f.column_rules.is_empty() && flow != Flow::Block {
            vec![Vec::new(); lanes]
        } else { Vec::new() };
        let parallel = if overflowing(self.axis, f) { Some(start + size) } else { leads };
        let outer = self.open;
        let outer_sides = self.sides;
        // The flow itself is the multicol box's content, styled as that box.
        if !is_root { self.sides = trimmed_inside(f, self.sides) }
        if let Some((_, height)) = footer { self.open.1 += height }
        for i in 0..items.len() {
            let item = items[i];
            let lane = &mut frontiers[item.lane];
            // A negative margin draws an item back over what it follows.
            let pull = if item.child { f.children[item.index].margin.top.min(0.0) } else { 0.0 };
            let mut k = 0;
            while k < lane.open.len() {
                let p = items[lane.open[k]];
                if p.bottom + pull > item.top + SAME_EDGE {
                    k += 1;
                    continue;
                }
                lane.open.swap_remove(k);
                lane.follows = true;
                if p.child && p.bottom > p.top + SAME_EDGE { lane.filled = Some(p.placed.1.column) }
                if p.bottom >= lane.old - SAME_EDGE {
                    let margin = if p.child { end_margin(&f.children[p.index]).max(0.0) } else { 0.0 };
                    lane.margin = if p.bottom > lane.old + SAME_EDGE { margin } else { lane.margin.max(margin) };
                }
                if p.bottom > lane.old + SAME_EDGE {
                    lane.forced = p.break_after;
                } else if p.bottom > lane.old - SAME_EDGE {
                    lane.forced |= p.break_after;
                }
                lane.old = lane.old.max(p.bottom);
                lane.new = lane.new.max(p.placed.1);
            }
            let (mut here, mut old, follows, lane_margin, filled) = (lane.new, lane.old, lane.follows, lane.margin, lane.filled);
            let forced_here = (item.break_before || lane.forced) && self.height < f32::MAX;
            // What clears a pushed float follows it; what only cannot lie under it starts
            // where the flow is, and passes the float's column by.
            let mut beside: Option<(f32, f32)> = None;
            // The room a pushed left float gives up beside a box that was set next to it.
            let mut freed: Option<(f32, f32)> = None;
            if item.child && !pushed.is_empty() {
                let c = &f.children[item.index];
                if c.style.box_style.float == Float::None && avoids_floats(c) {
                    freed = pushed.iter().find(|p| p.side == Float::Left && item.top < p.bottom - SAME_EDGE
                            && item.bottom > p.top + SAME_EDGE && c.pos.x - c.margin.left >= p.right - SAME_EDGE)
                        .map(|p| (p.right - p.left, p.start));
                }
                for p in pushed.iter().filter(|p| item.top >= p.bottom - SAME_EDGE) {
                    if clears(c.style.box_style.clear, p.side) || c.style.box_style.float != Float::None {
                        old = old.max(p.bottom);
                        here = here.max(p.end);
                    } else if avoids_floats(c) {
                        old = old.max(p.bottom);
                        beside = Some(beside.map_or((p.start, p.end.y), |b| (b.0.min(p.start), b.1.max(p.end.y))));
                    }
                }
            }
            let mut space = item.top - old;
            // A row gap is dropped at a break; the item's own margin stays after a forced one.
            let margin = if item.child { start_margin(&f.children[item.index]).max(0.0) } else { 0.0 };
            // The margin of a later flex line's first item sets it apart from the column top
            // as a box before it would.
            let broken = forced_here && if follows {
                // A negative margin can leave a column looking empty after what it holds.
                flow == Flow::Block || here.y > self.top(here.column) + EPSILON || filled == Some(here.column)
            } else {
                flow == Flow::Lines && item.lane > 0 && here.y + space > self.top(here.column) + EPSILON
            };
            // A row gap or margin adjoining an unforced break is dropped (CSS Break 3 §5.2),
            // as is free space distributed there (Flexbox 1 §10).
            // A table's captions and rows follow one another as blocks do.
            let blocks = flow == Flow::Block
                || matches!(f.style.box_style.display, Display::Table | Display::InlineTable);
            let adjoining = if blocks { margin.max(lane_margin) } else { margin };
            let truncates = row_gap > 0.0 || (blocks && adjoining > 0.0);
            let gap = follows && space > 0.0
                && (distributed || truncates && space <= row_gap + adjoining + SAME_EDGE);
            // A break inside the row gap ahead of free space drops the rest of the gap.
            let in_gap = follows && row_gap > 0.0 && space > row_gap + adjoining + SAME_EDGE
                && here.y + space >= self.limit(here) - EPSILON
                && here.y + space - row_gap <= self.limit(here) + EPSILON;
            // So is the rest of a first margin that reaches past its column.
            let leading = !follows && flow == Flow::Block && space > 0.0 && space <= margin + SAME_EDGE
                && space > self.height && here.y + space > self.limit(here) + EPSILON;
            if leading {
                self.next_column(&mut here);
                space = 0.0;
            } else if broken {
                self.next_column(&mut here);
                if gap { space = margin }
            } else if in_gap || gap && here.y + space >= self.limit(here) - EPSILON {
                self.next_column(&mut here);
                space = 0.0;
            }
            let dropped = (gap || in_gap) && space < item.top - old;
            // Inside a spanning item a synthetic track edge suppresses the
            // crossing rule, but starts no new item. Keep the remaining
            // tracks at their used positions in a definite-height grid.
            if dropped && item.empty_track && !lane.open.is_empty() && !block_size.is_auto() {
                let rest = lane.new.y + item.top - old - here.y;
                if rest > 0.0 { self.space(&mut here, rest); }
            }
            // A grid item's margin belongs to its row, not the row gutter.
            if dropped && f.grid_abspos.is_some() { space = margin; }
            if dropped && !dropped_gaps.is_empty() {
                let changes = &mut dropped_gaps[item.lane];
                let hi = item.top - margin;
                if changes.last().is_none_or(|&(_, end, _)| end != hi) {
                    changes.push((if in_gap { hi-row_gap } else { old }, hi, here.y-start-hi));
                }
            }
            // A grid item's negative margin reaches above the row, but
            // cannot move the item back into the previous fragmentainer.
            if pull < 0.0 && f.grid_abspos.is_some() {
                self.space(&mut here, space - pull);
                if here.y >= self.limit(here) - EPSILON { self.next_column(&mut here) }
                here.y += pull;
            } else {
                self.space(&mut here, space);
            }
            if item.child {
                if self.apply && here.column > 0.0 && here.y < self.top(here.column) - EPSILON {
                    self.raised.push((f.children[item.index].order, here.column));
                }
                if footer.is_some_and(|(i, _)| i == item.index) { self.open.1 = outer.1 }
                self.leads = parallel.filter(|_| item.top <= before + SAME_EDGE);
                let column = here.column;
                if item.keep > 0.0 && self.leads.is_none() { self.fit(&mut here, item.keep) }
                if f.grid_abspos.is_some() && (broken || here.column > column) {
                    items[i].deferred = here.column;
                }
                self.tail = item.tail;
                let child = &f.children[item.index];
                let float = child.style.box_style.float;
                let outer_excluded = self.excluded;
                if beside.is_some() { self.excluded = beside }
                // A float takes its block-end margin to the column with it.
                if float != Float::None {
                    let border_end = here.y + child.size.height;
                    let limit = self.limit(here);
                    if !self.at_top(here) && border_end <= limit + EPSILON && border_end + child.margin.bottom > limit + EPSILON {
                        self.next_column(&mut here);
                    }
                }
                let natural = here;
                if child.id.is_some() && child.size.height == 0.0 && child.lines.is_empty() && self.at_top(here) {
                    self.barrier = Some(here.column);
                }
                let cs = &child.style.box_style;
                let basis = &cs.limits.flex_basis;
                let (child_size, _, max) = self.axis.block_sizes(cs);
                let grow = auto_column && max.is_auto()
                    && (child_size.is_auto() || !basis.is_auto() && basis.resolve_opt(None).is_none());
                // A monolithic item determines its row's own cut. Only
                // overflow *inside* a parallel item is local to that flow.
                let parallel_content = parallel_flow || ((item.parallel || lanes > 1) && !monolithic(self.axis, child));
                let placed = self.place(&mut f.children[item.index], &mut here, parallel_content, grow);
                self.excluded = outer_excluded;
                items[i].placed = (placed, here);
                if self.apply {
                    f.children[item.index].pos.y = placed - start;
                    if let Some((width, _)) = freed.filter(|f| here.y <= f.1 + EPSILON) {
                        f.children[item.index].pos.x -= width;
                    }
                }
                if let Some((_, height)) = header.filter(|h| h.0 == item.index) { self.open.0 += height }
                if float != Float::None {
                    // A float lengthens only a box that holds it.
                    let held = item.bottom <= size + SAME_EDGE;
                    // One moved to a later column does not hold back what follows it.
                    if placed > natural.y + EPSILON && placed >= self.column_end(natural.column) - EPSILON {
                        let c = &f.children[item.index];
                        pushed.push(Pushed { side: float, top: item.top, bottom: item.bottom,
                            left: c.pos.x - c.margin.left, right: c.pos.x + c.size.width + c.margin.right,
                            start: placed, end: here });
                        if held { end = end.max(here) }
                        continue;
                    }
                    if !held {
                        frontiers[item.lane].open.push(i);
                        continue;
                    }
                }
            } else if item.empty_track {
                let top = here.y;
                self.space(&mut here, item.bottom - item.top);
                items[i].placed = (top, here);
            } else {
                let height = item.bottom - item.top;
                let (over, under) = self.half_leading(f, item.index);
                let keep = item.keep.max(height) - under;
                if !self.at_top(here) && here.y + keep > self.limit(here) + EPSILON {
                    self.next_column(&mut here);
                }
                let over = if self.at_top(here) && self.barrier != Some(here.column) { over } else { 0.0 };
                self.fit(&mut here, keep - over);
                // The end is trimmed where the line fits its column no other way.
                let under = (here.y + height - over - self.limit(here)).clamp(0.0, under);
                if self.apply {
                    let line = &mut f.lines[item.index];
                    let by = here.y - over - start - line.rect.y;
                    line.rect.y += by + over;
                    line.rect.height -= over + under;
                    line.baseline += by;
                    for part in &mut line.items {
                        let child = match part {
                            FragItem::Text(t) => {
                                t.rect.y += by;
                                continue;
                            }
                            FragItem::InlineBox { child, rect } => {
                                rect.y += by;
                                *child
                            }
                            FragItem::Atomic { child } => *child,
                        };
                        if !std::mem::replace(&mut moved[child], true) {
                            f.children[child].pos.y += by;
                        }
                    }
                }
                let taken = height - over - under;
                here.y += taken;
                items[i].placed = (here.y - taken, here);
            }
            frontiers[item.lane].open.push(i);
            end = end.max(here);
        }
        // A dropped gap still consumes its pattern value. Map surviving
        // strips from their original coordinates into each lane's new flow.
        if dropped_gaps.iter().any(|changes| !changes.is_empty()) {
            let mut edges = vec![f32::INFINITY; dropped_gaps.len()];
            if flow == Flow::Lines {
                for it in items.iter().filter(|i| i.child) {
                    edges[it.lane] = edges[it.lane].min(f.children[it.index].pos.x);
                }
            }
            let left = f.border.left + f.padding.left;
            let grid = f.grid_abspos.is_some();
            // In row lanes each inter-item rule ends with its own lane.
            // Only a track rule can extend through a suppressed row gap.
            let track_rule = grid && crate::grid::lanes::axis(&f.style.box_style) != Some(1);
            let flex_column = !grid && flow == Flow::Lines;
            f.column_rules.retain_mut(|rule| {
                let r = &mut rule.rect;
                let lane = edges.partition_point(|x| *x < left + r.x + 0.5 * r.width).saturating_sub(1);
                let changes = &dropped_gaps[lane];
                let map = |y: f32| {
                    let n = changes.partition_point(|&(_, hi, _)| hi <= y + SAME_EDGE);
                    if n == 0 { y } else { y + changes[n-1].2 }
                };
                if rule.horizontal {
                    let center = before + r.y + 0.5 * r.height;
                    let i = changes.partition_point(|&(_, hi, _)| hi < center);
                    if changes.get(i).is_some_and(|&(lo, _, _)| center >= lo) { return false; }
                    r.y += map(center) - center;
                } else if !flex_column {
                    let top = map(before + r.y);
                    let bottom = before + r.bottom();
                    let n = changes.partition_point(|&(lo, _, _)| lo < bottom - SAME_EDGE);
                    let end = if track_rule && changes.get(n).is_some_and(|&(lo, _, _)| (lo-bottom).abs() <= SAME_EDGE) {
                        map(changes[n].1)
                    } else if flow == Flow::Lines && (bottom-content).abs() <= SAME_EDGE {
                        end.y - start
                    } else { map(bottom) };
                    r.y = top - before;
                    r.height = end - top;
                }
                true
            });
        }
        self.open = outer;
        self.sides = outer_sides;
        self.reached = self.reached.max(end.y);
        if self.apply {
            self.repeat(f, header.take(), footer.take(), from, end, start);
        }
        // A flex or grid container places its static positions itself, not after an item.
        if self.apply && (flow == Flow::Block || matches!(f.style.box_style.display, Display::Table | Display::InlineTable
            | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup)) {
            move_static_positions(f, &items, start);
        }
        if flow == Flow::Rows {
            self.stretch_row(f, &items, &mut end);
            if self.apply && f.grid_abspos.is_some() {
                move_grid_rows(f, &items, start);
            }
        }
        *at = end;
        // A column flex item sized by content in an unconstrained main axis
        // can grow when a break pushes part of its content into another column.
        let expanded = grow_flex && end.column > from.column;
        let (block_size, min, max) = self.axis.block_sizes(&f.style.box_style);
        let auto = expanded || block_size.is_auto()
            || matches!(flow, Flow::Rows if f.style.box_style.display != Display::Flex
                && f.style.box_style.display != Display::Grid);
        let fits = expanded || content <= size - after + SAME_EDGE;
        if (cloned && self.axis.definite(f)) || (!cloned && (!auto || !fits)) {
            // The box ends where its own height says, whatever its content does.
            if cloned {
                self.space(at, size - after - content);
            } else {
                *at = from;
                self.space(at, size - after);
            }
        } else {
            let mut trailing = size - after - content;
            if expanded { trailing = trailing.max(0.0); }
            // A stretched item's spare room absorbs growth before its row expands.
            if auto && self.axis.definite(f) && !cloned && trailing > 0.0 {
                trailing = (trailing - (at.y - start - content).max(0.0)).max(0.0);
            }
            let margin = items.iter().filter(|i| i.child && i.bottom >= content - SAME_EDGE)
                .fold(0.0f32, |m, i| m.max(end_margin(&f.children[i.index])));
            // A margin that reaches past the column is cut off there (CSS Break 3 §5.2).
            if (flow == Flow::Block || f.style.box_style.display == Display::Flex) && trailing > 0.0 && trailing <= margin + SAME_EDGE
                && at.y + trailing > self.limit(*at) + EPSILON
            {
                at.y = at.y.max(self.limit(*at));
            } else {
                self.space(at, trailing);
            }
        }
        if cloned {
            self.open.0 -= before;
            self.open.1 -= after;
            at.y += after;
        } else {
            self.space(at, after);
        }
        // Auto-sized flex containers can grow to accommodate items pushed
        // across a break only until the used maximum is reached.
        if auto && f.style.box_style.display == Display::Flex && !max.is_auto() {
            let bs = &f.style.box_style;
            let (min, max) = crate::sizing::min_max(min, max,
                None, before + after, bs.limits.box_sizing);
            let bound = max.max(min) + before + after;
            if at.y - start > bound {
                *at = from;
                self.space(at, bound);
            }
        }
        // Room taken by cloned decorations, or by a float it passes, lengthens a sized box too.
        let added_room = (self.open.0 > 0.0 || self.open.1 > 0.0 || self.excluded.is_some()) && at.y - start > size + SAME_EDGE;
        if self.apply && (cloned || added_room || (auto && fits)) {
            let grown = at.y - start;
            let by = grown - f.size.height;
            for c in f.children.iter_mut().filter(|c| column_part(c)) {
                c.size.height += by;
            }
            for area in f.abs.iter_mut().filter_map(|a| a.static_align.as_mut()) {
                area.rect.height += by;
            }
            if let Some(grid) = &mut f.grid_abspos {
                if self.axis.vertical { grid.width += by } else { grid.height += by }
            }
            f.size.height = grown;
        }
        self.reached = clip.unwrap_or(self.reached).max(at.y);
        start
    }

    fn place_columns(&mut self, f: &mut Frag<'a>, at: &mut At) -> f32 {
        if at.y >= self.limit(*at) - EPSILON && at.y > self.top(at.column) + EPSILON {
            self.next_column(at);
        }
        // Nothing of it fits the room left: the box starts in the next column.
        let held = f.children.first().map_or(0.0, |c| c.pos.y + held(self.axis, c, self.height));
        if at.y + held > self.limit(*at) + EPSILON && at.y > self.top(at.column) + EPSILON
            && held <= self.height
        {
            self.next_column(at);
        }
        // What no column holds overflows its column whole.
        if held > self.height {
            self.fit(at, held);
        }
        let start = at.y;
        if held <= self.height && self.height < f32::MAX
            && (at.y + f.size.height > self.limit(*at) + EPSILON || positioned(f))
        {
            let first = self.limit(*at) - at.y - f.border.top - f.padding.top;
            let rest = self.height - self.open.0 - self.open.1;
            if first > 0.5 && rest > 0.5 {
                if let Some(nest) = self.nest.as_mut() {
                    nest(f, first, rest);
                }
            }
        }
        let overflow = overflow_extent(f, self.axis, start, Frame::Logical);
        self.space(at, f.size.height);
        self.reached = self.reached.max(at.y).max(overflow);
        start
    }

    /// The child of a table that is its `group` and repeats in every column it continues in:
    /// one that must not break and takes at most a quarter of a column. Returns its index
    /// and height.
    fn repeated(&self, f: &Frag<'_>, group: Display) -> Option<(usize, f32)> {
        if self.height == f32::MAX { return None }
        f.children.iter().enumerate()
            .find(|(_, c)| c.style.box_style.display == group)
            .filter(|(_, c)| avoids_inside(c) && c.size.height * 4.0 <= self.height + EPSILON)
            .map(|(i, c)| (i, c.size.height))
    }

    /// Reserve each repeated section's position. Copy its contents in the
    /// slicer, after the positioned descendants have found their containing blocks.
    fn repeat(&self, f: &mut Frag<'_>, header: Option<(usize, f32)>, footer: Option<(usize, f32)>,
        from: At, end: At, start: f32) {
        if header.is_none() && footer.is_none() { return }
        let mut columns = vec![from.column];
        while columns.len() < MAX_COLUMNS && columns[columns.len() - 1] < end.column {
            columns.push(self.column_end(columns[columns.len() - 1]));
        }
        let mut copies = Vec::new();
        let mut reserve = |i: usize, y: f32| {
            let mut copy = crate::multicol_frag::shell(&f.children[i]);
            copy.size = f.children[i].size;
            copy.pos.x = f.children[i].pos.x;
            copy.pos.y = y - start;
            copies.push(copy);
        };
        if let Some((i, _)) = header {
            for &column in columns.iter().skip(1) {
                reserve(i, self.top(column));
            }
        }
        if let Some((i, height)) = footer {
            for &column in &columns[..columns.len() - 1] {
                reserve(i, self.column_end(column) - self.open.1 - height);
            }
        }
        f.children.extend(copies);
    }

    /// Equalize the outer block-end edges of stretched items. Sort once so
    /// a wide row takes linear work after sorting.
    fn stretch_row(&self, f: &mut Frag<'_>, items: &[Item], end: &mut At) {
        let cell = f.style.box_style.display == Display::TableRow;
        let mut ends: Vec<_> = items.iter().filter(|i| i.child).map(|i| {
            let mut edge = i.placed.1;
            let margin = f.children[i.index].margin.bottom.max(0.0);
            edge.y = (edge.y + margin).min(self.limit(edge)).max(edge.y);
            (i.bottom + margin, edge, i)
        }).collect();
        ends.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut rest = ends.as_slice();
        while let Some(&(bottom, first, _)) = rest.first() {
            let count = 1 + rest[1..].partition_point(|e| e.0 <= bottom + SAME_EDGE);
            let (row, next) = rest.split_at(count);
            let edge = row.iter().fold(first, |edge, e| edge.max(e.1));
            let deferred = row.iter().fold(f32::NEG_INFINITY, |y, e| y.max(e.2.deferred));
            for &(_, _, item) in row {
                // Growth of a deferred row cannot stretch a spanning item
                // that already finished in a preceding fragmentainer.
                if item.placed.1.y < deferred - EPSILON { continue }
                let c = &mut f.children[item.index];
                if !cell && (!self.axis.block_sizes(&c.style.box_style).0.is_auto() || c.content != PaintContent::Box) { continue }
                let mut stop = edge;
                stop.y -= c.margin.bottom.max(0.0);
                if stop.y > item.placed.1.y + EPSILON {
                    *end = end.max(stop);
                    if self.apply { c.size.height = stop.y - item.placed.0; }
                }
            }
            rest = next;
        }
    }
}

/// The grid lines enclosing positioned descendants follow their rows through
/// fragmentation. Match the old outer edges of in-flow items to the used
/// tracks. A break before a row moves its start, one inside it moves its end
/// and all following lines, including those of empty tracks.
fn move_grid_rows(f: &mut Frag<'_>, items: &[Item], start: f32) {
    let bs = &f.style.box_style;
    if !bs.positioned_containing_block() && !bs.establishes_abs_cb() { return }
    let Some(grid) = f.grid_abspos.as_mut().filter(|g| g.vertical.is_none()) else { return };
    let origin = f.border.top + f.padding.top;
    let mut shifts = vec![(None, None); grid.y_start.len()];
    for i in items.iter().filter(|i| i.child || i.empty_track) {
        let (before, after) = if i.child {
            let m = f.children[i.index].margin;
            (m.top, m.bottom)
        } else { (0., 0.) };
        let top = i.top - origin - before;
        let bottom = i.bottom - origin + after;
        let row = grid.y_start.partition_point(|&y| y < top - SAME_EDGE);
        if grid.y_start.get(row).is_some_and(|&y| y <= top + SAME_EDGE) {
            let shift = i.placed.0 - start - i.top;
            let offset = &mut shifts[row].0;
            *offset = Some(shift.min(offset.unwrap_or(shift)));
        }
        let row = grid.y_end.partition_point(|&y| y < bottom - SAME_EDGE);
        if grid.y_end.get(row).is_some_and(|&y| y <= bottom + SAME_EDGE) {
            let shift = i.placed.1.y - start - i.bottom;
            let offset = &mut shifts[row].1;
            *offset = Some(shift.max(offset.unwrap_or(shift)));
        }
    }
    let mut shift = 0.;
    for (row, (before, after)) in shifts.into_iter().enumerate() {
        shift = before.unwrap_or(shift);
        grid.y_start[row] += shift;
        shift = after.unwrap_or(shift);
        grid.y_end[row] = (grid.y_end[row] + shift).max(grid.y_start[row]);
    }
}

/// The static position of an out-of-flow box follows the content it sits in or after.
fn move_static_positions(f: &mut Frag<'_>, items: &[Item], start: f32) {
    for pending in f.abs.iter_mut().filter(|a| a.static_align.is_none()) {
        let y = pending.static_pos.y;
        // What starts at the position comes after it.
        let Some(item) = items.iter().filter(|i| i.top < y - SAME_EDGE)
            .max_by(|a, b| a.bottom.min(y).total_cmp(&b.bottom.min(y))) else { continue };
        let by = if y >= item.bottom - SAME_EDGE { item.placed.1.y - start - item.bottom }
            else { item.placed.0 - start - item.top };
        pending.static_pos.y += by;
    }
}

pub(super) struct Columns {
    pub cuts: Vec<f32>,
    /// Where the flow ends.
    pub end: f32,
    /// How far any of its boxes reaches.
    reached: f32,
    overflow: bool,
    longest: f32,
    pub raised: Vec<(u32, f32)>,
}

/// `flow` set in columns `height` tall. With `apply` the flow moves into them.
pub(super) fn fragment<'a>(flow: &mut Frag<'a>, trim: &Trim, height: f32, apply: bool, nest: Option<Nest<'_, 'a>>) -> Columns {
    let mut walk = Walk { axis: Axis::new(&flow.style), trim, sides: trim.root, root: true, barrier: None, nest, height: height.max(1.0), open: (0.0, 0.0), apply, overflow: false, reached: 0.0,
        tall: HashMap::new(), longest: 0.0, tail: 0.0, leads: None,
        raised: Vec::new(), excluded: None };
    let mut at = At { column: 0.0, y: 0.0 };
    walk.place(flow, &mut at, false, false);
    // The columns up to the last one, and those the overflow runs on into.
    let mut cuts = vec![0.0];
    let mut column = 0.0;
    while cuts.len() <= MAX_COLUMNS {
        let end = walk.column_end(column);
        cuts.push(end);
        if walk.height == f32::MAX || (column >= at.column - EPSILON && end >= walk.reached - EPSILON) { break }
        column = end;
    }
    Columns { cuts, end: at.y, reached: walk.reached, overflow: walk.overflow, longest: walk.longest, raised: walk.raised }
}

/// The smallest column height that sets `flow` in `count` columns.
pub(super) fn balanced<'a>(flow: &mut Frag<'a>, trim: &Trim, count: usize) -> f32 {
    let unbroken = fragment(flow, trim, f32::MAX, false, None);
    // Overflowing content reaches past where the flow ends.
    let whole = unbroken.end.max(unbroken.reached);
    // Forced breaks take columns of their own. Parallel flows (flex lines, row items) share
    // them, so a column as tall as the flow counts them: only forced breaks end it.
    let count = count.max(fragment(flow, trim, whole + 1.0, false, None).cuts.len() - 1);
    let fits = |flow: &mut Frag<'a>, height: f32| {
        let columns = fragment(flow, trim, height, false, None);
        !columns.overflow && columns.cuts.len() <= count + 1
    };
    let (mut low, mut high) = ((whole / count.max(1) as f32).max(unbroken.longest.min(whole)), whole);
    if fits(flow, low) {
        return low;
    }
    while high - low > 0.5 {
        let mid = (low + high) * 0.5;
        if fits(flow, mid) {
            high = mid;
        } else {
            low = mid;
        }
    }
    // Column heights that fit exactly are whole pixels more often than not.
    if fits(flow, high.floor()) { return high.floor() }
    high
}
