#![forbid(unsafe_code)]
//! The content of a printed document, broken into pages.
//!
//! Layout breaks content in one place, a multicol container, so the document is laid out as the
//! contents of one whose columns are page areas (CSS Fragmentation 3 calls both fragmentation
//! containers). The columns stand far enough apart that what overflows one never reaches the
//! next. [`Flow::new`] turns the break properties and `page` names of the boxes into column
//! breaks, once, and keeps which box each forced break starts with; [`Flow::lay_out`] lays the
//! tree out for one size of page area, and `print_laid.rs` finds out what is on each page.

use super::laid::{Laid, TOUCHING};
use super::Boxes;
use makepad_web_css::{
    tokenize, BoxSizing, BoxStyle, BreakInside, BreakValue, ComputedStyle, ContainerType, Direction, Display, Edges, FlexDirection, Float, LengthOrAuto,
    LengthPercentage, Overflow, PaintGroup, Position, PropId, Token, WritingMode,
};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_types::{Color, Rect, Size, TextMeasurer};
use std::collections::HashSet;
use std::sync::Arc;

/// Boxes that belong to no element, numbered from the end, which generated boxes never reach.
const COLUMNS: LayoutNodeId = LayoutNodeId(u32::MAX);
pub(super) const PAGES: LayoutNodeId = LayoutNodeId(u32::MAX - 1);
/// Room before content: where the pages before end in it, and (numbered down from here) after
/// the boxes that are longer than a page.
pub(super) const SPACER: LayoutNodeId = LayoutNodeId(u32::MAX - 2);

/// The break asked for at one edge of a box.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Want {
    #[default]
    Nothing,
    Page,
    Side(Side),
}

/// Which page has to follow a break; the recto is the side the first page is on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Side { Left, Right, Recto, Verso }

impl Want {
    /// This break met by a later one at the same place: the last side asked for wins (§3.1).
    fn then(self, later: Want) -> Want {
        match (self, later) {
            (_, Want::Nothing) | (Want::Side(_), Want::Page) => self,
            _ => later,
        }
    }
}

type Name = Option<Arc<str>>;

/// What the two edges of a box ask of its neighbours: breaks, and the pages (CSS Paged Media 3
/// §7.2) its content starts and ends on.
struct Ends { before: Want, after: Want, first: Name, last: Name }

/// A box that starts a page, whatever the size of the page.
pub(super) struct Mark {
    /// The box, or the boxes and texts of the line content, whichever layout knows first.
    pub ids: Vec<LayoutNodeId>,
    name: Name,
    side: Option<Side>,
}

/// How the children of a box follow each other.
#[derive(Clone, Copy, PartialEq)]
enum Order {
    /// Down the page, as siblings whose `page` is compared.
    Blocks,
    /// Down the page, but as items, rows or row groups, which have no `page` of their own.
    Stacked,
    /// Next to each other: a break in one is none in the others.
    Parallel,
}

/// Puts the items of a flex or grid container in the order they are laid out in.
fn visual_order(style: &ComputedStyle, items: &mut [&mut LayoutInputNode]) {
    let bs = &style.box_style;
    if !matches!(bs.display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid) { return; }
    items.sort_by_key(|item| if let LayoutInputNode::Element { style, .. } = item { style.box_style.pos.order } else { 0 });
    if matches!(bs.display, Display::Flex | Display::InlineFlex) && bs.flex_direction == FlexDirection::ColumnReverse { items.reverse(); }
}

fn order(style: &ComputedStyle) -> Order {
    match style.box_style.display {
        Display::Flex | Display::InlineFlex => match style.box_style.flex_direction {
            FlexDirection::Column | FlexDirection::ColumnReverse => Order::Stacked,
            _ => Order::Parallel,
        },
        Display::Grid | Display::InlineGrid | Display::TableRow => Order::Parallel,
        Display::Table | Display::InlineTable | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup => Order::Stacked,
        _ => Order::Blocks,
    }
}

enum Role {
    /// Generates nothing that could be broken before or after.
    Nothing,
    /// Out of flow, or a float.
    Aside,
    Line,
    Block,
}

fn role(node: &LayoutInputNode) -> Role {
    match node {
        LayoutInputNode::Text { text, .. } if text.trim_matches([' ', '\t', '\n', '\r', '\u{c}']).is_empty() => Role::Nothing,
        LayoutInputNode::Text { .. } => Role::Line,
        LayoutInputNode::Element { style, .. } => {
            let bs = &style.box_style;
            match bs.display {
                Display::None | Display::TableColumn | Display::TableColumnGroup => Role::Nothing,
                _ if matches!(bs.position, Position::Absolute | Position::Fixed) || bs.float != Float::None => Role::Aside,
                d if d.is_inline_level() => Role::Line,
                _ => Role::Block,
            }
        }
    }
}

/// The boxes that take part in the formatting context of `nodes`' parent: through
/// `display: contents`, and through inline boxes that have blocks in them.
fn participants<'t>(nodes: &'t mut [LayoutInputNode], out: &mut Vec<&'t mut LayoutInputNode>) {
    fn parts_a_line(nodes: &[LayoutInputNode]) -> bool {
        nodes.iter().any(|n| match role(n) {
            Role::Block => true,
            Role::Line => matches!(n, LayoutInputNode::Element { style, children, .. } if style.box_style.display == Display::Inline && parts_a_line(children)),
            _ => false,
        })
    }
    for node in nodes {
        let through = match &*node {
            LayoutInputNode::Element { style, children, .. } => match style.box_style.display {
                Display::Contents => true,
                Display::Inline => matches!(role(node), Role::Line) && parts_a_line(children),
                _ => false,
            },
            _ => false,
        };
        if !through { out.push(node); } else if let LayoutInputNode::Element { children, .. } = node { participants(children, out); }
    }
}

fn set_extra(style: &mut ComputedStyle, id: PropId, value: Option<&str>) {
    if value.is_some() || style.box_style.ext.is_some() {
        style.box_style.ext.get_or_insert_with(Default::default).set_extra(id, value.map(str::to_owned));
    }
}

fn set_break(node: &mut LayoutInputNode, edge: PropId) {
    if let LayoutInputNode::Element { style, .. } = node { set_extra(Arc::make_mut(style), edge, Some("column")); }
}

/// Takes the page breaks off the edges of a box, leaving the values that forbid one in the
/// terms of columns: a break between columns is the one layout makes, and a page has none.
fn take_breaks(style: &mut ComputedStyle) -> (Want, Want) {
    let Some(own) = style.multicol() else { return Default::default() };
    let mut edge = |id, value| {
        let (want, kept) = match value {
            BreakValue::Always | BreakValue::All | BreakValue::Page => (Want::Page, None),
            BreakValue::Left => (Want::Side(Side::Left), None),
            BreakValue::Right => (Want::Side(Side::Right), None),
            BreakValue::Recto => (Want::Side(Side::Recto), None),
            BreakValue::Verso => (Want::Side(Side::Verso), None),
            BreakValue::Avoid | BreakValue::AvoidPage => (Want::Nothing, Some("avoid")),
            _ => (Want::Nothing, None),
        };
        set_extra(style, id, kept);
        want
    };
    let wants = (edge(PropId::BreakBefore, own.break_before), edge(PropId::BreakAfter, own.break_after));
    let kept = matches!(own.break_inside, BreakInside::Avoid | BreakInside::AvoidPage).then_some("avoid");
    set_extra(style, PropId::BreakInside, kept);
    wants
}

/// Whether the box may not be broken (CSS Fragmentation 3 §4.1): nothing in it may count for
/// its size.
pub(super) fn monolithic(bs: &BoxStyle) -> bool {
    bs.ext.as_deref().and_then(|e| e.extra(PropId::Contain))
        .is_some_and(|v| v.split_ascii_whitespace().any(|word| matches!(word, "size" | "strict")))
}

/// Whether layout moves the box as a whole to the next column.
fn whole(bs: &BoxStyle) -> bool { monolithic(bs) || bs.has_layout_containment() || bs.is_size_container() }

/// Paper does not scroll, so a scroll container only clips, and it breaks like any other box.
fn unscroll(style: &mut ComputedStyle) {
    let bs = &mut style.box_style;
    if !bs.is_scroll_container() { return; }
    for overflow in [&mut bs.overflow_x, &mut bs.overflow_y] {
        if *overflow != Overflow::Visible { *overflow = Overflow::Clip; }
    }
    if bs.display == Display::Block { bs.display = Display::FlowRoot; }
    // As a flex or grid item it could get smaller than its contents.
    let limits = bs.limits_mut();
    for least in [&mut limits.min_width, &mut limits.min_height] {
        if *least == LengthOrAuto::Auto { *least = LengthOrAuto::px(0.0); }
    }
}

fn avoids_breaks(node: &LayoutInputNode) -> bool {
    matches!(node, LayoutInputNode::Element { style, .. }
        if style.multicol().is_some_and(|m| matches!(m.break_inside, BreakInside::Avoid | BreakInside::AvoidColumn)))
}

/// Nothing can break before a box that is the first on its page, so it does not help to keep
/// it whole: that would only leave the page empty.
fn starts_page(node: &mut LayoutInputNode) {
    let LayoutInputNode::Element { style, children, .. } = node else { return };
    set_extra(Arc::make_mut(style), PropId::BreakInside, None);
    let mut items = Vec::new();
    participants(children, &mut items);
    visual_order(style, &mut items);
    let first = items.into_iter().find(|n| matches!(role(n), Role::Line | Role::Block));
    if let Some(first) = first.filter(|n| matches!(role(n), Role::Block)) { starts_page(first); }
}

/// A positioned box that takes its place from the page, not from a box in it.
struct Aside {
    id: LayoutNodeId,
    /// Whether it asks for breaks inside.
    breaks: bool,
}

/// The value of `page` on a box whose parent's is `outer`.
fn page_name(style: &ComputedStyle, outer: &Name) -> Name {
    match style.box_style.ext.as_deref().and_then(|e| e.extra(PropId::Page)).map(tokenize).as_deref() {
        Some([Token::Ident(name)]) if !name.eq_ignore_ascii_case("auto") => Some(name.as_str().into()),
        _ => outer.clone(),
    }
}

/// The page the first, or the `last`, of the children `nodes` of a box is on.
fn edge_name(nodes: &mut [LayoutInputNode], outer: &Name, last: bool) -> Name {
    let mut items = Vec::new();
    participants(nodes, &mut items);
    let mut items = items.into_iter().map(|n| (role(n), n)).filter(|(role, _)| matches!(role, Role::Line | Role::Block));
    match if last { items.next_back() } else { items.next() } {
        Some((Role::Block, LayoutInputNode::Element { style, children, .. })) => {
            let name = page_name(style, outer);
            if order(style) == Order::Blocks { edge_name(children, &name, last) } else { name }
        }
        _ => outer.clone(),
    }
}

struct Walk {
    marks: Vec<Mark>,
    /// How many breaks were set, apart from those in positioned boxes.
    breaks: usize,
    /// The boxes layout does not break.
    wholes: Vec<LayoutNodeId>,
    asides: Vec<Aside>,
    /// The fixed boxes.
    fixed: Vec<LayoutNodeId>,
    vertical: bool,
    /// Inside boxes whose breaks move no other content: they start no page of the list.
    aside: bool,
    /// Offsets beyond this would put a box on another page; they mean "nowhere".
    reach: f32,
}

impl Walk {
    /// Keeps a box that is moved out of sight from coming into sight on another page.
    fn keep_in_reach(&self, style: &mut ComputedStyle) {
        let reach = self.reach;
        let far = |l: &LengthOrAuto| matches!(l, LengthOrAuto::Length(LengthPercentage::Px(v)) if v.abs() > reach);
        let near = |l: &mut LengthOrAuto| if let LengthOrAuto::Length(LengthPercentage::Px(v)) = l { *v = v.clamp(-reach, reach); };
        let inset = &style.box_style.pos.inset;
        if far(&inset.left) || far(&inset.right) {
            let inset = &mut style.box_style.pos_mut().inset;
            near(&mut inset.left);
            near(&mut inset.right);
        }
        near(&mut style.box_style.margin.left);
        near(&mut style.box_style.margin.right);
        if let LengthPercentage::Px(v) = style.inherited.text_indent {
            if v.abs() > reach { Arc::make_mut(&mut style.inherited).text_indent = LengthPercentage::Px(v.clamp(-reach, reach)); }
        }
    }

    fn set_break(&mut self, node: &mut LayoutInputNode, edge: PropId) {
        set_break(node, edge);
        self.breaks += 1;
    }

    fn aside(&mut self, node: &mut LayoutInputNode, name: &Name) {
        let outer = std::mem::replace(&mut self.aside, true);
        let breaks = self.breaks;
        let ends = self.block(node, name);
        self.aside = outer;
        let LayoutInputNode::Element { id, style, .. } = &*node else { return };
        match style.box_style.position {
            // Breaks in it do not break the boxes around it.
            Position::Fixed => {
                self.fixed.push(*id);
                self.breaks = breaks;
            }
            Position::Absolute => if !outer {
                self.asides.push(Aside { id: *id, breaks: self.breaks > breaks });
                self.breaks = breaks;
            },
            // A float can start a page too.
            _ => if ends.before != Want::Nothing { self.set_break(node, PropId::BreakBefore); },
        }
    }

    fn keep_all_in_reach(&self, nodes: &mut [LayoutInputNode]) {
        for node in nodes {
            let LayoutInputNode::Element { style, children, .. } = node else { continue };
            self.keep_in_reach(Arc::make_mut(style));
            self.keep_all_in_reach(children);
        }
    }

    /// Rewrites `node`, a block in the flow whose parent's used `page` is `outer`.
    fn block(&mut self, node: &mut LayoutInputNode, outer: &Name) -> Ends {
        let LayoutInputNode::Element { id, style, children, .. } = node else {
            return Ends { before: Want::Nothing, after: Want::Nothing, first: outer.clone(), last: outer.clone() };
        };
        let style = Arc::make_mut(style);
        self.keep_in_reach(style);
        unscroll(style);
        let name = page_name(style, outer);
        let ext = style.box_style.ext.as_deref();
        let columns = [PropId::ColumnCount, PropId::ColumnWidth, PropId::ColumnHeight].iter()
            .any(|id| ext.and_then(|e| e.extra(*id)).is_some_and(|v| v != "auto"));
        let (before, after) = take_breaks(style);
        let mut ends = Ends { before, after, first: name.clone(), last: name.clone() };
        // The columns of a multicol box keep their own breaks, and nothing breaks a whole box.
        let whole = whole(&style.box_style);
        let order = order(style);
        if whole { self.wholes.push(*id); }
        if columns || whole || style.inherited.writing_mode().is_vertical() != self.vertical {
            self.keep_all_in_reach(children);
            if order == Order::Blocks { (ends.first, ends.last) = (edge_name(children, &name, false), edge_name(children, &name, true)); }
            return ends;
        }
        let mut items = Vec::new();
        participants(children, &mut items);
        visual_order(style, &mut items);
        struct Last { at: usize, ends: Ends, is_block: bool, flat: bool }
        let mut last: Option<Last> = None;
        let (mut alone, mut follows, breaks) = (None, false, self.breaks);
        for i in 0..items.len() {
            let role = role(items[i]);
            let mark = self.marks.len();
            let here = match role {
                Role::Nothing => continue,
                Role::Aside => { self.aside(items[i], &name); continue; }
                Role::Line => {
                    self.keep_all_in_reach(std::slice::from_mut(items[i]));
                    Ends { before: Want::Nothing, after: Want::Nothing, first: name.clone(), last: name.clone() }
                }
                Role::Block => self.block(items[i], &name),
            };
            let is_block = matches!(role, Role::Block);
            alone = (!follows && is_block && avoids_breaks(items[i])).then_some(i);
            follows = true;
            if order == Order::Parallel {
                if here.before != Want::Nothing { self.set_break(items[i], PropId::BreakBefore); }
                if here.after != Want::Nothing { self.set_break(items[i], PropId::BreakAfter); }
                continue;
            }
            match &last {
                None => {
                    ends.before = ends.before.then(here.before);
                    if order == Order::Blocks { ends.first = here.first.clone(); }
                }
                // The rest of a line.
                Some(Last { is_block: false, .. }) if !is_block => {}
                Some(Last { at, ends: prev, flat, .. }) => {
                    let want = prev.after.then(here.before);
                    // What follows a box without a height is where that is, so on its page.
                    if want != Want::Nothing || order == Order::Blocks && !flat && prev.last != here.first {
                        if is_block {
                            self.set_break(items[i], PropId::BreakBefore);
                            starts_page(items[i]);
                        } else {
                            self.set_break(items[*at], PropId::BreakAfter);
                        }
                        if !self.aside {
                            let side = if let Want::Side(side) = want { Some(side) } else { None };
                            self.marks.insert(mark, Mark { ids: ids(items[i]), name: here.first.clone(), side });
                        }
                    }
                }
            }
            let flat = matches!(&*items[i], LayoutInputNode::Element { style, .. } if is_block && style.box_style.height.resolve_opt(None) == Some(0.0));
            last = Some(Last { at: i, ends: here, is_block, flat });
        }
        // Nothing breaks between the edge of a box and the only box in it, so the two avoid
        // breaks together.
        if let Some(only) = alone.filter(|_| self.breaks == breaks) {
            starts_page(items[only]);
            set_extra(style, PropId::BreakInside, Some("avoid"));
        }
        if let Some(Last { ends: end, .. }) = last {
            ends.after = end.after.then(ends.after);
            if order == Order::Blocks { ends.last = end.last; }
        }
        ends
    }
}

/// What layout knows a node by: its box, or all that a piece of line content is made of.
fn ids(node: &LayoutInputNode) -> Vec<LayoutNodeId> {
    fn all(node: &LayoutInputNode, out: &mut Vec<LayoutNodeId>) {
        match node {
            LayoutInputNode::Text { id, .. } => out.push(*id),
            LayoutInputNode::Element { id, children, .. } => {
                out.push(*id);
                children.iter().for_each(|c| all(c, out));
            }
        }
    }
    let mut out = Vec::new();
    match node {
        LayoutInputNode::Element { id, .. } if matches!(role(node), Role::Block) => out.push(*id),
        _ => all(node, &mut out),
    }
    out
}

fn has_background(style: &ComputedStyle) -> bool {
    style.box_style.paint.background_color.a > 0 || style.box_style.has_background_image()
}

fn drop_background(paint: &mut PaintGroup) {
    paint.background_color = Color::TRANSPARENT;
    paint.background_images.clear();
    paint.background_pictures.clear();
}

/// A document ready to be laid out in pages.
pub(super) struct Flow {
    /// The multicol box around the box around the root element's.
    tree: LayoutInputNode,
    root: LayoutNodeId,
    marks: Vec<Mark>,
    /// The boxes layout does not break.
    wholes: Vec<LayoutNodeId>,
    asides: Vec<Aside>,
    fixed: Vec<LayoutNodeId>,
    /// The area of the first page, which fixed boxes have their place in on every page.
    pub viewport: Size,
    mode: WritingMode,
    /// Whether the pages of a spread run from right to left.
    pub rtl: bool,
    /// The root's style with the background the root or the body gives the canvas (CSS
    /// Backgrounds 3 §2.11), which neither of the two then paints.
    pub canvas: Option<ComputedStyle>,
}

impl Flow {
    /// `viewport` is the area of the first page, `sheet` the size of all of it.
    pub(super) fn new(mut root: LayoutInputNode, boxes: &Boxes, viewport: Size, sheet: Size) -> Self {
        let mut canvas = None;
        let (mut mode, mut rtl, mut root_id) = Default::default();
        if let LayoutInputNode::Element { id, style, children, .. } = &mut root {
            let style = Arc::make_mut(style);
            let body = children.iter_mut().find_map(|c| match c {
                LayoutInputNode::Element { tag, style, .. } if tag == "body" => Some(Arc::make_mut(style)),
                _ => None,
            });
            let writing = body.as_ref().map_or(&*style, |b| &**b).inherited.writing_space();
            (mode, rtl, root_id) = (writing.mode, writing.dir == Direction::Rtl, id.0);
            if mode.is_vertical() { rtl = matches!(mode, WritingMode::VerticalRl | WritingMode::SidewaysRl); }
            // The viewport takes the overflow of the root and the body, and pages do not scroll.
            let visible = |s: &mut ComputedStyle| (s.box_style.overflow_x, s.box_style.overflow_y) = (Overflow::Visible, Overflow::Visible);
            if has_background(style) {
                canvas = Some(style.clone());
                drop_background(style.box_style.paint_mut());
            }
            if let Some(body) = body {
                if canvas.is_none() && has_background(body) {
                    let mut own = style.clone();
                    let (to, from) = (own.box_style.paint_mut(), &body.box_style.paint);
                    to.background_color = from.background_color;
                    to.background_images.clone_from(&from.background_images);
                    to.background_pictures.clone_from(&from.background_pictures);
                    to.background_sizes.clone_from(&from.background_sizes);
                    to.background_positions.clone_from(&from.background_positions);
                    to.background_repeats.clone_from(&from.background_repeats);
                    to.background_origins.clone_from(&from.background_origins);
                    canvas = Some(own);
                    drop_background(body.box_style.paint_mut());
                }
                visible(body);
            }
            visible(style);
            // Its margins are its own, and those in it do not go through it (CSS 2.1 §8.3.1).
            if style.box_style.display == Display::Block { style.box_style.display = Display::FlowRoot; }
        }
        let mut walk = Walk {
            marks: Vec::new(), breaks: 0, wholes: Vec::new(), asides: Vec::new(), fixed: Vec::new(),
            vertical: mode.is_vertical(), aside: false, reach: sheet.width.max(sheet.height),
        };
        let ends = walk.block(&mut root, &None);
        starts_page(&mut root);
        let root_id = LayoutNodeId(root_id);
        let side = if let Want::Side(side) = ends.before { Some(side) } else { None };
        walk.marks.insert(0, Mark { ids: vec![root_id], name: ends.first, side });
        let pages = LayoutInputNode::element(PAGES.0, "div", boxes.style("", None), vec![root]);
        let tree = LayoutInputNode::element(COLUMNS.0, "div", boxes.style("", None), vec![pages]);
        Self { tree, root: root_id, marks: walk.marks, wholes: walk.wholes, asides: walk.asides, fixed: walk.fixed, viewport, mode, rtl, canvas }
    }

    pub(super) fn first_name(&self) -> Option<&str> { self.marks[0].name.as_deref() }

    /// The styles of the multicol box, and of the box that is every page's containing block.
    fn column_styles(&self, boxes: &Boxes, page: Size, pitch: f32) -> (ComputedStyle, ComputedStyle) {
        let (inline, block) = if self.vertical() { (page.height, page.width) } else { (page.width, page.height) };
        let mode = match self.mode {
            WritingMode::HorizontalTb => "horizontal-tb",
            WritingMode::VerticalRl => "vertical-rl",
            WritingMode::VerticalLr => "vertical-lr",
            WritingMode::SidewaysRl => "sideways-rl",
            WritingMode::SidewaysLr => "sideways-lr",
        };
        let outer = boxes.style(&format!("display: block; writing-mode: {mode}; inline-size: {inline}px; block-size: {block}px; \
            column-count: 1; column-fill: auto; column-gap: {}px", pitch - inline), None);
        let inner = boxes.style(&format!("display: flow-root; position: relative; block-size: {block}px"), Some(&outer));
        (outer, inner)
    }

    /// Lays the document out in page areas of size `page`, on sheets of size `sheet`. `spacer`
    /// moves everything from a mark on down by a length.
    pub(super) fn lay_out(&mut self, boxes: &Boxes, page: Size, sheet: Size, spacer: Option<(usize, f32)>, measurer: &mut dyn TextMeasurer) -> Laid {
        let inline = if self.vertical() { page.height } else { page.width };
        // Whole pixels, so that every column starts where the first one did within its pixel.
        let pitch = (inline + 2.0 * sheet.width.max(sheet.height)).ceil();
        let styles = self.column_styles(boxes, page, pitch);
        if let LayoutInputNode::Element { style, children, .. } = &mut self.tree {
            *style = Arc::new(styles.0.clone());
            if let Some(LayoutInputNode::Element { style, .. }) = children.first_mut() { *style = Arc::new(styles.1.clone()); }
        }
        let room = |length: f32, number: u32| {
            let style = boxes.style(&format!("display: block; block-size: {length}px"), Some(&styles.1));
            LayoutInputNode::element(SPACER.0 - number, "div", style, Vec::new())
        };
        let set = |flow: &Self, tree: &LayoutInputNode, measurer: &mut dyn TextMeasurer| {
            Laid::new(compute_layout(tree, flow.viewport, measurer), COLUMNS, page, flow.mode, pitch, &flow.marks)
        };
        let spaced = |flow: &Self| {
            let mut tree = flow.tree.clone();
            if let Some((mark, length)) = spacer.filter(|s| s.1 > 0.0) {
                insert_before(&mut tree, if mark == 0 { PAGES } else { flow.marks[mark].ids[0] }, room(length, 0));
            }
            tree
        };
        let mut tree = spaced(self);
        let mut laid = set(self, &tree, measurer);
        while self.slice(&laid) | self.pin(&laid) {
            tree = spaced(self);
            laid = set(self, &tree, measurer);
        }
        // What follows a box that is longer than a page starts on the page where that ends.
        let follow = |tree: &mut LayoutInputNode, laid: &mut Laid, measurer: &mut dyn TextMeasurer| {
            let mut moved = HashSet::new();
            loop {
                let mut again = false;
                for (next, length) in laid.after_long_boxes() {
                    if moved.insert(next) && insert_before(tree, next, room(length, moved.len() as u32)).is_none() { again = true; }
                }
                if !again { break; }
                *laid = set(self, tree, measurer);
            }
            laid.paginate();
        };
        follow(&mut tree, &mut laid, measurer);
        laid.plain = spacer.is_none();

        // Positioned boxes do not share the breaks of the content: those that came out broken by
        // them are laid out in a flow of their own.
        let mut layers = Vec::new();
        let positioned = if self.asides.is_empty() { Default::default() } else { laid.positioned() };
        for aside in &self.asides {
            let Some((at, size, breaks)) = positioned.get(&aside.id).and_then(|nodes| laid.needs_own_flow(nodes, aside.breaks)) else { continue };
            if let Some(node) = find(&mut tree, aside.id) { layers.push((at, size, breaks, node.clone())); }
        }
        if layers.is_empty() { return laid; }
        for (.., node) in &layers {
            let LayoutInputNode::Element { id, .. } = node else { continue };
            if let Some(LayoutInputNode::Element { style, .. }) = find(&mut tree, *id) { Arc::make_mut(style).box_style.display = Display::None; }
        }
        let plain = laid.plain;
        laid = set(self, &tree, measurer);
        laid.paginate();
        laid.plain = plain;
        for ((along, down), size, breaks, mut node) in layers {
            let z = place_in_flow(&mut node, self.mode, along, down.min(0.0), size, page);
            let mut content = vec![node];
            if down > 0.0 { content.insert(0, room(down, 0)); }
            if !breaks {
                // All one piece from the top of the first page, so that it stays where it is.
                let length = down.max(0.0) + if self.vertical() { size.width } else { size.height };
                let style = boxes.style(&format!("display: flow-root; contain: size; block-size: {length}px"), Some(&styles.1));
                content = vec![LayoutInputNode::element(SPACER.0 - 1, "div", style, content)];
            }
            let pages = LayoutInputNode::element(PAGES.0, "div", styles.1.clone(), content);
            let mut tree = LayoutInputNode::element(COLUMNS.0, "div", styles.0.clone(), vec![pages]);
            let mut layer = set(self, &tree, measurer);
            follow(&mut tree, &mut layer, measurer);
            laid.layers.push((z, layer));
        }
        laid.layers.sort_by_key(|l| l.0);
        laid
    }

    /// Lets the boxes that layout keeps whole, but which may be broken, do so where they came
    /// out longer than a page. Whether there were any. Layout loses count of the pages after
    /// a whole box at the top of one it overflows, so there one that may not be broken is broken
    /// too.
    fn slice(&mut self, laid: &Laid) -> bool {
        let (vertical, page) = (self.vertical(), laid.height());
        let length = |rect: Rect| if vertical { rect.width } else { rect.height };
        let mut long = Vec::new();
        self.wholes.retain(|id| {
            let fits = laid.tree.find(*id).is_none_or(|n| {
                length(n.border_box) <= page + TOUCHING || monolithic(&n.style.box_style) && !laid.leads(n)
            });
            if !fits { long.push(*id); }
            fits
        });
        for id in &long {
            let Some(LayoutInputNode::Element { style, .. }) = find(&mut self.tree, *id) else { continue };
            let style = Arc::make_mut(style);
            let bs = &mut style.box_style;
            if bs.display == Display::Block { bs.display = Display::FlowRoot; }
            if bs.is_size_container() { bs.fx_mut().container_type = ContainerType::Normal; }
            set_extra(style, PropId::Contain, None);
        }
        !long.is_empty()
    }

    /// Gives fixed boxes that stay where they are in the text a place on the page: the column
    /// that text came to says nothing about it. Whether there were any.
    fn pin(&mut self, laid: &Laid) -> bool {
        let vertical = self.vertical();
        let mut pinned = false;
        for &id in &self.fixed {
            let Some(node) = laid.tree.find(id) else { continue };
            let Some(LayoutInputNode::Element { style, .. }) = find(&mut self.tree, id) else { continue };
            let bs = &mut Arc::make_mut(style).box_style;
            let (start, end) = if vertical { (&bs.pos.inset.top, &bs.pos.inset.bottom) } else { (&bs.pos.inset.left, &bs.pos.inset.right) };
            if !start.is_auto() || !end.is_auto() { continue; }
            let (along, column) = laid.along(node.border_box);
            if column == 0 { continue; }
            let margin = if vertical { &bs.margin.top } else { &bs.margin.left }.resolve(self.viewport.width).unwrap_or(0.0);
            let inset = &mut bs.pos_mut().inset;
            *if vertical { &mut inset.top } else { &mut inset.left } = LengthOrAuto::px(along - margin);
            pinned = true;
        }
        pinned
    }

    /// The name of the page that column `column` is.
    pub(super) fn name(&self, laid: &Laid, column: usize) -> Option<&str> {
        self.marks[laid.mark_before(column)].name.as_deref()
    }

    /// The side of the spread column `column` has to be on: whether it is the left.
    pub(super) fn wants_left(&self, laid: &Laid, column: usize) -> Option<bool> {
        let at_top = self.marks.iter().zip(&laid.marks).filter(|(_, p)| p.is_some_and(|p| p.column == column));
        Some(match at_top.filter_map(|(m, _)| m.side).last()? {
            Side::Left => true,
            Side::Right => false,
            Side::Recto => self.rtl,
            Side::Verso => !self.rtl,
        })
    }

    /// Lays out again for another size of page area from column `column` of `old` on, and the
    /// column that content starts now.
    pub(super) fn resume(&mut self, old: &Laid, column: usize, boxes: &Boxes, page: Size, sheet: Size, measurer: &mut dyn TextMeasurer) -> (Laid, usize) {
        let mark = old.mark_before(column);
        let mut laid = self.lay_out(boxes, page, sheet, None, measurer);
        if old.marks[mark].is_some_and(|p| p.column == column) {
            let at = laid.marks[mark].map_or(0, |p| p.column);
            return (laid, at);
        }
        // The page ends in the middle of the content. Moving that down until it is at the top
        // of a column gives the pages after it; text set in other lines can need another turn.
        const TURNS: usize = 4;
        let height = laid.height();
        let Some(anchor) = old.top(column) else {
            let column = laid.nearest(column);
            return (laid, column);
        };
        let mut length = 0.0;
        for turn in 0..TURNS {
            let Some(at) = laid.find(&anchor) else { break };
            if at.down.abs() < TOUCHING || turn + 1 == TURNS { return (laid, at.column); }
            length = (length + height - at.down).rem_euclid(height);
            laid = self.lay_out(boxes, page, sheet, Some((mark, length)), measurer);
        }
        let column = laid.nearest(column);
        (laid, column)
    }

    pub(super) fn root_box(&self) -> LayoutNodeId { self.root }

    /// Whether the pages follow each other along the x axis of the content.
    pub(super) fn vertical(&self) -> bool { self.mode.is_vertical() }
}

/// The element `id`.
fn find(node: &mut LayoutInputNode, id: LayoutNodeId) -> Option<&mut LayoutInputNode> {
    match node {
        LayoutInputNode::Element { id: own, .. } if *own == id => Some(node),
        LayoutInputNode::Element { children, .. } => children.iter_mut().find_map(|c| find(c, id)),
        LayoutInputNode::Text { .. } => None,
    }
}

/// Turns a positioned box into one in the flow at the same place: `along` the lines of a page
/// and `down` its top, with the `size` it had. Returns its `z-index`.
fn place_in_flow(node: &mut LayoutInputNode, mode: WritingMode, along: f32, down: f32, size: Size, page: Size) -> i32 {
    let LayoutInputNode::Element { style, .. } = node else { return 0 };
    let bs = &mut Arc::make_mut(style).box_style;
    let px = LengthOrAuto::px;
    let vertical = mode.is_vertical();
    let stretched = { let i = &bs.pos.inset; if vertical { !i.left.is_auto() && !i.right.is_auto() } else { !i.top.is_auto() && !i.bottom.is_auto() } };
    bs.position = Position::Relative;
    // Nothing outside shares its formatting context.
    bs.display = match bs.display.blockify() { Display::Block => Display::FlowRoot, display => display };
    bs.pos_mut().inset = Edges { top: LengthOrAuto::Auto, right: LengthOrAuto::Auto, bottom: LengthOrAuto::Auto, left: LengthOrAuto::Auto };
    let fixed_length = stretched || !if vertical { &bs.width } else { &bs.height }.is_auto();
    let limits = bs.limits_mut();
    limits.box_sizing = BoxSizing::BorderBox;
    (limits.max_width, limits.max_height) = (LengthOrAuto::Auto, LengthOrAuto::Auto);
    let zero = px(0.0);
    if vertical {
        limits.min_height = LengthOrAuto::Auto;
        bs.height = px(size.height);
        if fixed_length { bs.width = px(size.width); }
        let (left, right) = if matches!(mode, WritingMode::VerticalRl | WritingMode::SidewaysRl) { (zero, px(down)) } else { (px(down), zero) };
        bs.margin = Edges { top: px(along), right, bottom: px(page.height - along - size.height), left };
    } else {
        limits.min_width = LengthOrAuto::Auto;
        bs.width = px(size.width);
        if fixed_length { bs.height = px(size.height); }
        bs.margin = Edges { top: px(down), right: zero.clone(), bottom: zero, left: px(along) };
    }
    bs.pos.z_index.unwrap_or(0)
}

/// Puts `new` in front of the box or text `at`, in its place after a forced break.
fn insert_before(node: &mut LayoutInputNode, at: LayoutNodeId, mut new: LayoutInputNode) -> Option<LayoutInputNode> {
    let LayoutInputNode::Element { children, .. } = node else { return Some(new) };
    let found = children.iter().position(|c| match c {
        LayoutInputNode::Element { id, .. } | LayoutInputNode::Text { id, .. } => *id == at,
    });
    if let Some(i) = found {
        if let LayoutInputNode::Element { style, .. } = &mut children[i] {
            if style.multicol().is_some_and(|m| m.break_before == BreakValue::Column) {
                set_extra(Arc::make_mut(style), PropId::BreakBefore, None);
                set_break(&mut new, PropId::BreakBefore);
            }
        }
        children.insert(i, new);
        return None;
    }
    let mut new = Some(new);
    for child in children {
        new = insert_before(child, at, new?);
    }
    new
}
