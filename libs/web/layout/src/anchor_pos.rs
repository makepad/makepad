#![forbid(unsafe_code)]
//! CSS Anchor Positioning 1: an absolutely positioned box's anchors (§2), the
//! `position-area` grid that replaces its containing block (§3), `anchor-center`
//! self-alignment (§3.2), the try tactics and `@position-try` options (§4) and
//! the values of `anchor()` and `anchor-size()` (§4.2, §5.1).

use crate::paintable::{Frag, FragItem, PaintContent};
use crate::anchor_scroll::{AnchorReads, AnchorScroll};
use crate::LayoutNodeId;
use crate::writing_flex_pos::start_at_max;
use makepad_web_css::{Visibility,
    AnchorDimension, AnchorQuery, AnchorSide, AnchorTree, ComputedStyle, LengthOrAuto, LengthPercentage, Overflow, Position, PropId,
    WritingSpace,
};
use makepad_web_types::{Point, Rect, Size};
use std::sync::Arc;

/// How a positioned box sits against its default anchor.
pub(crate) struct Placement {
    /// The anchor's border box, in the space of the containing block the box is laid out in.
    pub anchor: Rect,
    /// The physical grid tracks selected by `position-area`, including try tactics.
    pub tracks: Option<[Tracks; 2]>,
    /// The unmodified positioning area, before the anchor moves its grid lines.
    pub grid: Rect,
    /// The containing block before `position-area` narrowed it, which an
    /// overflowing box is still kept inside, in the same space.
    pub cb: Rect,
    /// Extra reachable space on the scrollable side of the initial containing block.
    pub initial_overflow: Option<Size>,
}

/// One `position-try-fallbacks` option: a `<position-area>`, or try tactics on
/// the base style or on that of a `@position-try` rule.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TryOption {
    Area(String),
    Tactics { rule: Option<String>, tactics: Vec<Tactic> },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Tactic {
    Block,
    Inline,
    Start,
    X,
    Y,
}

/// The box's `position-try-fallbacks` options, in order.
pub(crate) fn try_options(style: &ComputedStyle) -> Vec<TryOption> {
    let Some(list) = ext(style, PropId::PositionTryFallbacks).filter(|l| *l != "none") else { return Vec::new() };
    list.split(", ")
        .map(|entry| {
            let named = entry.split(' ').any(|w| w.starts_with("--"));
            let tactics: Vec<Tactic> = entry.split(' ').filter_map(|w| match w {
                "flip-block" => Some(Tactic::Block),
                "flip-inline" => Some(Tactic::Inline),
                "flip-start" => Some(Tactic::Start),
                "flip-x" => Some(Tactic::X),
                "flip-y" => Some(Tactic::Y),
                _ => None,
            }).collect();
            if !named && tactics.is_empty() {
                return TryOption::Area(entry.to_owned());
            }
            TryOption::Tactics { rule: named.then(|| entry.to_owned()), tactics }
        })
        .collect()
}

// Physical sides are numbered top, right, bottom, left.
const TOP: usize = 0;
const RIGHT: usize = 1;
const BOTTOM: usize = 2;
const LEFT: usize = 3;

fn is_x(side: usize) -> bool {
    side == RIGHT || side == LEFT
}

fn opposite(side: usize) -> usize {
    (side + 2) % 4
}

/// The start edge of the x or y axis in a writing space.
fn start_side(ws: WritingSpace, x: bool) -> usize {
    match (x, start_at_max(ws, x)) {
        (true, false) => LEFT,
        (true, true) => RIGHT,
        (false, false) => TOP,
        (false, true) => BOTTOM,
    }
}

/// Where the tactics, applied in order, take each side (§4.5.1).
fn permutation(tactics: &[Tactic], cb: WritingSpace) -> [usize; 4] {
    const MIRROR_X: [usize; 4] = [TOP, LEFT, BOTTOM, RIGHT];
    const MIRROR_Y: [usize; 4] = [BOTTOM, RIGHT, TOP, LEFT];
    let block_x = cb.inline_is_y();
    let mut sides = [TOP, RIGHT, BOTTOM, LEFT];
    for tactic in tactics {
        let step = match tactic {
            Tactic::X => MIRROR_X,
            Tactic::Y => MIRROR_Y,
            Tactic::Block => if block_x { MIRROR_X } else { MIRROR_Y },
            Tactic::Inline => if block_x { MIRROR_Y } else { MIRROR_X },
            Tactic::Start => {
                // Swaps the block and inline axes across the start-start corner.
                let (block, inline) = (start_side(cb, block_x), start_side(cb, !block_x));
                let mut step = [0; 4];
                step[block] = inline;
                step[inline] = block;
                step[opposite(block)] = opposite(inline);
                step[opposite(inline)] = opposite(block);
                step
            }
        };
        sides = sides.map(|s| step[s]);
    }
    sides
}

/// Applies a tactic permutation to the box's insets, margins, sizes and
/// self-alignment; `anchor()` values follow in [`apply_anchor_values`].
fn flip_style(style: &mut ComputedStyle, sides: [usize; 4], cb: WritingSpace) {
    let swap = is_x(sides[TOP]);
    let bs = &mut style.box_style;
    let inset = bs.pos.inset.clone();
    let margin = bs.margin.clone();
    for (from, &to) in sides.iter().enumerate() {
        *bs.pos_mut().inset.side_mut(to) = inset.side(from).clone();
        *bs.margin.side_mut(to) = margin.side(from).clone();
    }
    if swap {
        std::mem::swap(&mut bs.width, &mut bs.height);
        let limits = bs.limits_mut();
        std::mem::swap(&mut limits.min_width, &mut limits.min_height);
        std::mem::swap(&mut limits.max_width, &mut limits.max_height);
    }
    // `align-self` runs along the block axis, `justify-self` along the inline one.
    let block_x = cb.inline_is_y();
    let mirrored = [block_x, !block_x].map(|x| {
        let source = x != swap;
        sides[start_side(cb, source)] != start_side(cb, x)
    });
    let logical = if block_x {
        ["start", "start"]
    } else if start_side(cb, true) == LEFT {
        ["start", "end"]
    } else {
        ["end", "start"]
    };
    style.flip_self_alignment(swap, mirrored, logical, block_x);
}

/// The size of the inset-modified containing block of `size` a placed box's insets
/// leave, `auto` taken as zero (§4.6).
pub(crate) fn imcb_size(f: &Frag<'_>, size: Size) -> Size {
    let bs = &f.style.box_style;
    let inset = |v: &makepad_web_css::LengthOrAuto, basis: f32| v.resolve(basis).unwrap_or(0.0);
    let w = size.width - inset(&bs.pos.inset.left, size.width) - inset(&bs.pos.inset.right, size.width);
    let h = size.height - inset(&bs.pos.inset.top, size.height) - inset(&bs.pos.inset.bottom, size.height);
    Size::new(w.max(0.0), h.max(0.0))
}

/// True when the placed box's margin box fits its inset-modified containing block (§4.6).
pub(crate) fn fits_imcb(f: &Frag<'_>, size: Size) -> bool {
    let bs = &f.style.box_style;
    let inset = |v: &makepad_web_css::LengthOrAuto, basis: f32| v.resolve(basis).unwrap_or(0.0);
    let (l, r) = (inset(&bs.pos.inset.left, size.width), inset(&bs.pos.inset.right, size.width));
    let (t, b) = (inset(&bs.pos.inset.top, size.height), inset(&bs.pos.inset.bottom, size.height));
    const EPS: f32 = 0.01;
    f.pos.x - f.margin.left >= l - EPS
        && f.pos.x + f.size.width + f.margin.right <= size.width - r + EPS
        && f.pos.y - f.margin.top >= t - EPS
        && f.pos.y + f.size.height + f.margin.bottom <= size.height - b + EPS
}

/// `position-try-order`: `None` for `normal`, else whether it ranks by room along y.
pub(crate) fn try_order(style: &ComputedStyle, cb: WritingSpace) -> Option<bool> {
    match ext(style, PropId::PositionTryOrder)? {
        "most-width" => Some(false),
        "most-height" => Some(true),
        "most-block-size" => Some(!cb.inline_is_y()),
        "most-inline-size" => Some(cb.inline_is_y()),
        _ => None,
    }
}

/// The alignment `normal` takes in a `position-area` (§3.1.2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum AreaAlign {
    /// A physical fraction of the free space (0: left/top, 1: right/bottom).
    Factor(f32),
    AnchorCenter,
}

impl Placement {
    /// The anchor's center along x (`vertical: false`) or y.
    pub(crate) fn anchor_center(&self, vertical: bool) -> f32 {
        if vertical { self.anchor.y + self.anchor.height * 0.5 } else { self.anchor.x + self.anchor.width * 0.5 }
    }
}

fn ext(style: &ComputedStyle, id: PropId) -> Option<&str> {
    style.box_style.ext.as_ref().and_then(|e| e.extra(id))
}

fn anchor_style(style: &ComputedStyle) -> Option<&makepad_web_css::AnchorStyle> {
    style.box_style.ext.as_ref()?.anchor.as_deref()
}

/// True when the box's `align-self` (`block_axis`) or `justify-self` is `anchor-center`.
pub(crate) fn self_anchor_center(style: &ComputedStyle, block_axis: bool) -> bool {
    let id = if block_axis { PropId::AlignSelf } else { PropId::JustifySelf };
    ext(style, id).is_some_and(|s| s.rsplit(' ').next() == Some("anchor-center"))
}

/// What the tree above a positioned box says about its anchors.
pub(crate) struct Scope {
    /// Tree order of the positioned box.
    pub(crate) of: u32,
    /// Tree order of the element above it.
    pub(crate) scope: u32,
    record: Record,
}

enum Record {
    /// That element is the box's implicit anchor.
    Implicit,
    /// The box's `position-anchor: match-parent`, resolved on that element.
    Matched(Option<DefaultAnchor<'static>>),
}

/// Layout ids from here up are the caller's generated boxes (pseudo-elements).
const GENERATED_IDS: u32 = 0x8000_0000;

/// Records the element of tree order `parent` as the implicit anchor of the
/// generated box of tree order `of`: a pseudo-element's is its originating
/// element, the nearest one above it (§2.2). The first record stands. Only a box
/// that can read it is recorded, which keeps the records few.
pub(crate) fn note_implicit(scopes: &mut Vec<Scope>, id: Option<LayoutNodeId>, style: &ComputedStyle, of: u32, parent: u32) {
    // A fallback option may bring the `position-area` that `normal` waits for.
    let area = has_area(style) || ext(style, PropId::PositionTryFallbacks).is_some_and(|f| f != "none");
    let wanted = matches!(default_anchor(style, Some(parent), area, None), Some(DefaultAnchor::Implicit(_)));
    if wanted && id.is_some_and(|id| id.0 >= GENERATED_IDS) && implicit_anchor(scopes, of).is_none() {
        scopes.push(Scope { of, scope: parent, record: Record::Implicit });
    }
}

/// Resolves `position-anchor: match-parent` for the box of tree order `of`, whose
/// parent element is styled `parent_style`: it takes the parent's default anchor,
/// and none when the property does not apply to the parent. The first record
/// stands.
pub(crate) fn note_match_parent(scopes: &mut Vec<Scope>, style: &ComputedStyle, of: u32, parent_style: &ComputedStyle, parent: u32) {
    if ext(style, PropId::PositionAnchor) != Some("match-parent") || matched_anchor(scopes, of).is_some() {
        return;
    }
    let found = matches!(parent_style.box_style.position, Position::Absolute | Position::Fixed).then(|| {
        let implicit = implicit_anchor(scopes, parent);
        let matched = matched_anchor(scopes, parent);
        default_anchor(parent_style, implicit, has_area(parent_style), matched).map(DefaultAnchor::into_owned)
    }).flatten();
    scopes.push(Scope { of, scope: parent, record: Record::Matched(found) });
}

pub(crate) fn implicit_anchor(scopes: &[Scope], of: u32) -> Option<u32> {
    scopes.iter().find(|s| s.of == of && matches!(s.record, Record::Implicit)).map(|s| s.scope)
}

/// What the box's `position-anchor: match-parent` resolved to, when it has that.
fn matched_anchor(scopes: &[Scope], of: u32) -> Option<&Option<DefaultAnchor<'static>>> {
    scopes.iter().filter(|s| s.of == of).find_map(|s| match &s.record {
        Record::Matched(anchor) => Some(anchor),
        _ => None,
    })
}

/// The box's default anchor (§2.2).
#[derive(Clone)]
enum DefaultAnchor<'a> {
    Named(std::borrow::Cow<'a, str>, AnchorTree),
    /// The element of this tree order.
    Implicit(u32),
}

impl DefaultAnchor<'_> {
    fn into_owned(self) -> DefaultAnchor<'static> {
        match self {
            Self::Named(name, tree) => DefaultAnchor::Named(name.into_owned().into(), tree),
            Self::Implicit(order) => DefaultAnchor::Implicit(order),
        }
    }
}

/// `position-anchor`, where `normal` takes the implicit anchor only beside a
/// `position-area` (`area`).
fn default_anchor<'a>(
    style: &'a ComputedStyle,
    implicit: Option<u32>,
    area: bool,
    matched: Option<&Option<DefaultAnchor<'static>>>,
) -> Option<DefaultAnchor<'a>> {
    match ext(style, PropId::PositionAnchor).unwrap_or("normal") {
        name if name.starts_with("--") => {
            let tree = anchor_style(style).map(|a| a.position_tree.clone()).unwrap_or_default();
            Some(DefaultAnchor::Named(name.into(), tree))
        }
        "match-parent" => matched.cloned().flatten(),
        "auto" => implicit.map(DefaultAnchor::Implicit),
        "normal" if area => implicit.map(DefaultAnchor::Implicit),
        _ => None,
    }
}

fn has_area(style: &ComputedStyle) -> bool {
    ext(style, PropId::PositionArea).is_some_and(|a| a != "none")
}

/// Inclusive tree-order intervals of elements with `anchor-scope`. Record these
/// while building boxes, before `display: contents` and positioned descendants
/// lose their original ancestry. Scopes with the same first box nest in order.
#[derive(Default)]
pub(crate) struct NamedScopes {
    entries: Vec<NamedScope>,
    current: Option<usize>,
}

struct NamedScope {
    first: u32,
    last: u32,
    tree: AnchorTree,
    names: String,
    parent: Option<usize>,
}

impl NamedScopes {
    pub(crate) fn enter(&mut self, style: &ComputedStyle, first: u32) -> bool {
        let Some(names) = ext(style, PropId::AnchorScope).filter(|n| *n != "none") else { return false };
        let parent = self.current.replace(self.entries.len());
        let tree = anchor_style(style).map(|a| a.scope_tree.clone()).unwrap_or_default();
        self.entries.push(NamedScope { first, last: first, tree, names: names.to_owned(), parent });
        true
    }

    pub(crate) fn leave(&mut self, last: u32) {
        let entry = &mut self.entries[self.current.unwrap()];
        entry.last = last;
        self.current = entry.parent;
    }

    /// Start at the most recently opened scope, skipping closed siblings via
    /// the parent chain. Only anchors matching the requested name need a lookup.
    fn innermost(&self, order: u32, name: &str, tree: &AnchorTree) -> Option<usize> {
        let mut i = self.entries.partition_point(|entry| entry.first <= order).checked_sub(1)?;
        loop {
            let entry = &self.entries[i];
            if order <= entry.last && entry.tree == *tree && (entry.names == "all" || entry.names.split(", ").any(|n| n == name)) {
                return Some(i);
            }
            i = entry.parent?;
        }
    }
}

/// What a positioned box resolves its anchors against.
pub(crate) struct Anchors<'a, 'b> {
    /// The fragment of the containing block.
    pub(crate) frag: &'a Frag<'b>,
    pub(crate) scopes: &'a [Scope],
    pub(crate) named_scopes: &'a NamedScopes,
    pub(crate) initial: bool,
    /// The box's tree order.
    pub(crate) order: u32,
    /// An out-of-flow anchor must precede this; a top-layer box takes any.
    pub(crate) before: u32,
    /// The box renders in the top layer. Tree order stands in for top layer
    /// order, which layout does not receive.
    pub(crate) top_layer: bool,
    pub(crate) cb_ws: WritingSpace,
    /// An inline containing block inside `frag`: only its content has anchors.
    pub(crate) within: Option<LayoutNodeId>,
}

#[derive(Clone, Copy)]
struct Found {
    id: LayoutNodeId,
    order: u32,
    /// Relative to the border box of the containing block's fragment.
    rect: Rect,
    /// Fixed, or inside a fixed box: it does not scroll with the document.
    fixed: bool,
    /// Neither `visibility: hidden` nor wholly clipped by a box between it and the
    /// containing block. Scroll containers are judged by paint, once scrolled.
    visible: bool,
    /// The nearest scroll container of the x and y axes, inside the containing block.
    scrollers: [Option<u32>; 2],
}

impl Anchors<'_, '_> {
    /// What an overflowing box stays inside: the containing block, reaching out
    /// to an anchor beyond it and, in a scroll container, to the content the
    /// container scrolls.
    fn bounds(&self, anchor: Rect, origin: Point, size: Size) -> Rect {
        let all = union(Rect::new(0.0, 0.0, size.width, size.height), anchor);
        let bs = &self.frag.style.box_style;
        if bs.overflow_x == Overflow::Visible && bs.overflow_y == Overflow::Visible {
            return all;
        }
        self.frag.children.iter().fold(all, |all, c| {
            union(all, Rect::new(c.pos.x - origin.x, c.pos.y - origin.y, c.size.width, c.size.height))
        })
    }

    /// What a `position-area` grid spans: the containing block, or in a scroll
    /// container its scrollable area, out to the in-flow content and its end padding.
    fn area_rect(&self, origin: Point, size: Size, fixed: bool) -> Rect {
        let mut area = Rect::new(0.0, 0.0, size.width, size.height);
        if self.initial {
            // CSS Position 4 §2: the document's scrollable containing block
            // includes the root margin box. Fixed positioning uses the viewport.
            if fixed { return area; }
            let m = self.frag.margin;
            return union(area, Rect::new(-origin.x - m.left, -origin.y - m.top,
                self.frag.size.width + m.horizontal(), self.frag.size.height + m.vertical()));
        }
        if !self.frag.style.box_style.is_scroll_container() {
            return area;
        }
        let padding = self.frag.padding;
        let (neg_x, neg_y) = crate::paintable::scroll_overflow_neg(&self.frag.style);
        for c in self.frag.children.iter().filter(|c| !c.style.is_out_of_flow()) {
            // The scrollable containing block follows normal flow, before relative
            // positioning. Only the reachable end edge can extend the padding box.
            let x = c.pos.x - c.relative_shift.x - origin.x;
            let y = c.pos.y - c.relative_shift.y - origin.y;
            if neg_x {
                area.x = area.x.min(x - c.margin.left.max(0.0) - padding.left);
            } else {
                area.width = area.width.max(x + c.size.width + c.margin.right.max(0.0) + padding.right);
            }
            if neg_y {
                area.y = area.y.min(y - c.margin.top.max(0.0) - padding.top);
            } else {
                area.height = area.height.max(y + c.size.height + c.margin.bottom.max(0.0) + padding.bottom);
            }
        }
        area.width -= area.x;
        area.height -= area.y;
        area
    }

    /// The border box of the box `target` names under the containing block: the
    /// last of a name in tree order within the box's own `anchor-scope`. An
    /// out-of-flow box of the same containing block counts only when it comes
    /// first. An inline containing block prefers its own in-flow content and any
    /// out-of-flow box, which carries no inline ancestry; failing those, any box.
    /// Cost: one walk of the containing block's subtree per target and box, two
    /// for an inline containing block that holds no anchor of the name.
    fn find(&self, target: &DefaultAnchor<'_>) -> Option<Found> {
        self.within.and_then(|_| self.search(target, self.within)).or_else(|| self.search(target, None))
    }

    fn search(&self, target: &DefaultAnchor<'_>, within: Option<LayoutNodeId>) -> Option<Found> {
        struct Search<'s> {
            target: &'s DefaultAnchor<'s>,
            named_scopes: &'s NamedScopes,
            before: u32,
            order: u32,
            /// Top layer anchors before this order are visible to the box.
            top_layer_before: u32,
            within: Option<LayoutNodeId>,
            best: Option<Found>,
        }
        /// What a box hands down to its descendants.
        #[derive(Clone, Copy)]
        struct Below {
            fixed: bool,
            positioned: bool,
            clip: Option<Rect>,
            scrollers: [Option<u32>; 2],
            /// Inside the inline containing block, when there is one.
            inside: bool,
        }
        fn walk(f: &Frag<'_>, to_cb: [f32; 6], below: Below, s: &mut Search<'_>) {
            let Below { fixed, positioned, clip, scrollers, inside } = below;
            for (index, c) in f.children.iter().enumerate() {
                let inside = inside || c.style.is_out_of_flow() || std::iter::successors(c.inline_parent, |&i| f.children[i].inline_parent)
                    .any(|i| f.children[i].id == s.within);
                if !positioned && c.style.is_out_of_flow() && c.order >= s.before {
                    continue;
                }
                // §2.3: a top layer element anchors only boxes in higher top layers.
                if ext(&c.style, PropId::Overlay) == Some("auto") && c.order >= s.top_layer_before {
                    continue;
                }
                // §2.5: transforms count, as the axis-aligned box around the result.
                // An inline box is the pieces it has on its parent's lines.
                let border = if c.content == PaintContent::Inline { inline_bounds(f, index) } else { None };
                let border = border.unwrap_or(Rect::new(c.pos.x, c.pos.y, c.size.width, c.size.height));
                let size = Rect::new(0.0, 0.0, border.width, border.height);
                let mut m = compose(to_cb, [1.0, 0.0, 0.0, 1.0, border.x, border.y]);
                if let Some(t) = c.style.box_style.transform_matrix(size) {
                    m = compose(m, t);
                }
                // A sticky anchor holds its place while the document scrolls under it.
                let fixed = fixed || matches!(c.style.box_style.position, Position::Fixed | Position::Sticky);
                let wanted = inside && match *s.target {
                    DefaultAnchor::Named(ref name, ref query) => ext(&c.style, PropId::AnchorName).is_some_and(|names| {
                        if !names.split(", ").any(|n| n == &**name) { return false; }
                        let document = AnchorTree::default();
                        let tree = anchor_style(&c.style).map_or(&document, |a| &a.name_tree);
                        query.sees(tree)
                            && s.named_scopes.innermost(c.order, name, tree) == s.named_scopes.innermost(s.order, name, tree)
                    }),
                    DefaultAnchor::Implicit(order) => c.order == order,
                };
                if let Some(id) = c.id.filter(|_| wanted && s.best.is_none_or(|b| c.order >= b.order)) {
                    let mut rect = bounds(m, size);
                    let mut visible = c.style.inherited.visibility == Visibility::Visible && clip.is_none_or(|clip| overlaps(clip, rect));
                    // A box fragmented across columns is the union of its fragments.
                    if let Some(other) = s.best.filter(|b| b.order == c.order) {
                        rect = union(rect, other.rect);
                        visible |= other.visible;
                    }
                    s.best = Some(Found { id, order: c.order, rect, fixed, visible, scrollers });
                }
                // Its own children sit where its fragment does, not where the pieces do.
                m = compose(to_cb, [1.0, 0.0, 0.0, 1.0, c.pos.x, c.pos.y]);
                if let Some(t) = c.style.box_style.transform_matrix(size) {
                    m = compose(m, t);
                }
                let (clip_x, clip_y) = match c.style.box_style.is_scroll_container() {
                    true => (false, false),
                    false => c.style.box_style.clip_axes(),
                };
                let clip = if clip_x || clip_y {
                    // Unclipped axes keep the outer window, or take all the plane.
                    let own = bounds(m, Rect::new(c.border.left, c.border.top,
                        (size.width - c.border.horizontal()).max(0.0), (size.height - c.border.vertical()).max(0.0)));
                    let outer = clip.unwrap_or(Rect::new(-1e7, -1e7, 2e7, 2e7));
                    let (x0, x1) = if clip_x { (own.x.max(outer.x), own.right().min(outer.right())) } else { (outer.x, outer.right()) };
                    let (y0, y1) = if clip_y { (own.y.max(outer.y), own.bottom().min(outer.bottom())) } else { (outer.y, outer.bottom()) };
                    Some(Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)))
                } else {
                    clip
                };
                let bs = &c.style.box_style;
                let scrolls = |o| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
                let scrollers = [
                    if scrolls(bs.overflow_x) { Some(c.order) } else { scrollers[0] },
                    if scrolls(bs.overflow_y) { Some(c.order) } else { scrollers[1] },
                ];
                let positioned = positioned || bs.position != Position::Static;
                walk(c, m, Below { fixed, positioned, clip, scrollers, inside }, s);
            }
        }
        let top_layer_before = if self.top_layer { self.order } else { 0 };
        let mut search = Search { target, named_scopes: self.named_scopes, before: self.before, order: self.order,
            top_layer_before, within, best: None };
        let below = Below { fixed: false, positioned: false, clip: None, scrollers: [None; 2], inside: within.is_none() };
        walk(self.frag, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], below, &mut search);
        search.best
    }
}

/// The box around the line pieces of the inline box `parent.children[index]`.
fn inline_bounds(parent: &Frag<'_>, index: usize) -> Option<Rect> {
    parent.lines.iter().flat_map(|l| &l.items)
        .filter_map(|item| match item {
            FragItem::InlineBox { child, rect } if *child == index => Some(*rect),
            _ => None,
        })
        .reduce(union)
}

/// The box around `a` and `b`.
fn union(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

/// `outer` after `inner`, as CSS `[a b c d e f]` matrices.
pub(crate) fn compose([a, b, c, d, e, f]: [f32; 6], [g, h, i, j, k, l]: [f32; 6]) -> [f32; 6] {
    [a * g + c * h, b * g + d * h, a * i + c * j, b * i + d * j, a * k + c * l + e, b * k + d * l + f]
}

/// The box around `r`'s corners under `m`.
pub(crate) fn bounds([a, b, c, d, e, f]: [f32; 6], r: Rect) -> Rect {
    let corners = [(r.x, r.y), (r.right(), r.y), (r.x, r.bottom()), (r.right(), r.bottom())]
        .map(|(x, y)| (a * x + c * y + e, b * x + d * y + f));
    let low = corners.iter().fold((f32::MAX, f32::MAX), |m, p| (m.0.min(p.0), m.1.min(p.1)));
    let high = corners.iter().fold((f32::MIN, f32::MIN), |m, p| (m.0.max(p.0), m.1.max(p.1)));
    Rect::new(low.0, low.1, high.0 - low.0, high.1 - low.1)
}

/// Whether `a` and `b` share any point, an empty box counting where it lies.
fn overlaps(a: Rect, b: Rect) -> bool {
    a.x <= b.right() && b.x <= a.right() && a.y <= b.bottom() && b.y <= a.bottom()
        && a.width > 0.0 && a.height > 0.0
}

/// Whether `position-visibility` (Anchor Positioning 1 §6) has the box `condition`.
pub(crate) fn hides_on(style: &ComputedStyle, condition: &str) -> bool {
    ext(style, PropId::PositionVisibility).unwrap_or("anchor-visible").split_ascii_whitespace().any(|w| w == condition)
}

/// True when the box names a default anchor, used or not: in a scroll container
/// that alone has it laid out in the scrollable area.
pub(crate) fn names_anchor(style: &ComputedStyle) -> bool {
    ext(style, PropId::PositionAnchor).is_some_and(|name| name.starts_with("--"))
}

/// True when the box waits for anchors: it has values that read them, or has a
/// default anchor and uses it.
pub(crate) fn uses_anchor(style: &ComputedStyle, scopes: &[Scope], of: u32) -> bool {
    anchor_style(style).is_some_and(|a| !a.values.is_empty() || !a.tries.is_empty())
        || default_anchor(style, implicit_anchor(scopes, of), has_area(style), matched_anchor(scopes, of)).is_some()
            && (has_area(style)
                || self_anchor_center(style, true)
                || self_anchor_center(style, false)
                || ext(style, PropId::PositionTryFallbacks).is_some_and(|f| f != "none"))
}

/// A positioned box's containing block and style for one try option.
pub(crate) struct Anchored {
    /// Relative to the border box of the containing block's fragment.
    pub(crate) origin: Point,
    pub(crate) size: Size,
    /// The box's style, when anchors or the option change it.
    pub(crate) style: Option<Arc<ComputedStyle>>,
    pub(crate) placement: Option<Placement>,
    /// An anchor the box reads scrolls with the document.
    pub(crate) scrolls: bool,
    /// `position-visibility` hides the box for its default anchor.
    pub(crate) hidden: bool,
    /// The default anchor, which the box follows when it scrolls.
    pub(crate) anchor: Option<AnchorScroll>,
    /// There is a scrolling box between the anchor and this containing block.
    pub(crate) nested_scroll: bool,
}

/// The default anchor of a box whose position reads none: `position-visibility`
/// still follows it.
pub(crate) fn unread_default_anchor(anchors: &Anchors<'_, '_>, style: &ComputedStyle) -> Option<AnchorScroll> {
    let implicit = implicit_anchor(anchors.scopes, anchors.order);
    let matched = matched_anchor(anchors.scopes, anchors.order);
    let target = default_anchor(style, implicit, has_area(style), matched)?;
    anchors.find(&target).map(|found| AnchorScroll { anchor: found.id, reads: [AnchorReads::No; 2] })
}

/// The containing block and style of a positioned box, whose own containing
/// block is `size` at `origin`, under `option` or else its base style. `None`
/// when the option cannot apply.
pub(crate) fn resolve(
    anchors: &Anchors<'_, '_>,
    style: &Arc<ComputedStyle>,
    origin: Point,
    size: Size,
    option: Option<&TryOption>,
) -> Option<Anchored> {
    let cb_ws = anchors.cb_ws;
    let (base, tactics, area) = match option {
        None => (style, &[][..], None),
        Some(TryOption::Area(a)) => (style, &[][..], Some(a.as_str())),
        Some(TryOption::Tactics { rule, tactics }) => {
            let base = match rule {
                Some(entry) => {
                    let tries = &anchor_style(style)?.tries;
                    &tries.iter().find(|(e, _)| e == entry)?.1
                }
                None => style,
            };
            (base, tactics.as_slice(), None)
        }
    };
    let sides = permutation(tactics, cb_ws);
    let own_ws = base.inherited.writing_space();
    // Anchor rectangles are relative to the containing block from here on.
    let relative = |f: Found| {
        (Rect::new(f.rect.x - origin.x, f.rect.y - origin.y, f.rect.width, f.rect.height), f.fixed)
    };
    let area = area.or_else(|| ext(base, PropId::PositionArea).filter(|a| *a != "none"));
    let implicit = implicit_anchor(anchors.scopes, anchors.order);
    let matched = matched_anchor(anchors.scopes, anchors.order);
    let target = default_anchor(base, implicit, area.is_some(), matched);
    let found = target.as_ref().and_then(|target| anchors.find(target));
    let visible = found.is_none_or(|f| f.visible);
    let default = found.map(relative);
    let tracks = default.and(area).and_then(|a| area_tracks(a, cb_ws, own_ws)).map(|t| flip_tracks(t, sides));
    if matches!(option, Some(TryOption::Area(_))) && tracks.is_none() {
        return None;
    }
    // With a default anchor, a scroll container's box is laid out in its
    // scrollable area, which a `position-area` grid then divides.
    let grid = if default.is_some() {
        anchors.area_rect(origin, size, base.box_style.position == Position::Fixed)
    } else {
        Rect::new(0.0, 0.0, size.width, size.height)
    };
    let cb = tracks.zip(default).map_or(grid, |(tracks, (anchor, _))| area_box(tracks, grid, anchor));
    let moved = |r: Rect| Rect::new(r.x - cb.x, r.y - cb.y, r.width, r.height);
    let placement = default.map(|(anchor, _)| Placement {
        anchor: moved(anchor),
        tracks,
        grid,
        cb: moved(anchors.bounds(anchor, origin, size)),
        // Absolute boxes can extend the document on its scrollable side. A
        // fixed box may only use overflow already supplied by the root.
        initial_overflow: (anchors.initial && tracks.is_some()).then(|| {
            if base.box_style.position == Position::Fixed {
                Size::new((anchors.frag.size.width - size.width).max(0.0),
                    (anchors.frag.size.height - size.height).max(0.0))
            } else {
                Size::new(f32::INFINITY, f32::INFINITY)
            }
        }),
    });
    let mut scrolls = default.is_some_and(|(_, fixed)| !fixed);
    let values = anchor_style(base).map_or(&[][..], |a| &a.values);
    let flipped = !tactics.is_empty();
    let changed = flipped || !values.is_empty() || !Arc::ptr_eq(base, style);
    let mut reads_default = area.is_some() || self_anchor_center(base, true) || self_anchor_center(base, false);
    // Which physical axes follow the default anchor when it scrolls.
    let mut follows = [if area.is_some() { AnchorReads::Edge } else { AnchorReads::No }; 2];
    let default_scrollers = found.map(|f| f.scrollers);
    let resolved = changed.then(|| {
        let mut out = (**base).clone();
        if flipped {
            flip_style(&mut out, sides, cb_ws);
        }
        for value in values {
            let Some(from) = Slot::of(value.id) else { continue };
            let to = from.flipped(sides);
            let basis = to.basis(Size::new(cb.width, cb.height), cb_ws);
            let length = value.eval(&mut |query| {
                let (name, anchor_side, dimension) = match query {
                    AnchorQuery::Side(name, side) => (name, Some(*side), None),
                    AnchorQuery::Size(name, dimension) => (name, None, *dimension),
                };
                reads_default |= name.is_none();
                let named = match name {
                    Some(name) => Some(anchors.find(&DefaultAnchor::Named(name.as_str().into(), value.tree.clone()))?),
                    None => found,
                }?;
                let (anchor, fixed) = relative(named);
                // Another anchor scrolls with the default one in the axes they
                // have the same scroll container for (§3.5).
                if let (Some(_), Slot::Inset(side), Some(scrollers)) = (anchor_side, to, default_scrollers) {
                    let axis = usize::from(!is_x(side));
                    if named.scrollers[axis] == scrollers[axis] {
                        follows[axis] = AnchorReads::Edge;
                    }
                }
                let anchor = moved(anchor);
                let px = match anchor_side {
                    Some(side) => {
                        let (Slot::Inset(from), Slot::Inset(to)) = (from, to) else { return None };
                        inset_to(side, anchor, from, to, sides, Size::new(cb.width, cb.height), cb_ws, own_ws)?
                    }
                    None => anchor_length(dimension, anchor, from, sides, cb_ws, own_ws),
                };
                scrolls |= !fixed;
                Some(px)
            });
            to.set(&mut out, length.map(|l| l.resolve(basis)));
        }
        Arc::new(out)
    });
    let area_origin = Point::new(origin.x + cb.x, origin.y + cb.y);
    let hidden = !visible && hides_on(style, "anchor-visible")
        || reads_default && default.is_none() && hides_on(style, "anchor-valid");
    let vertical = own_ws.mode.is_vertical();
    for (id, axis) in [(PropId::AlignSelf, usize::from(!vertical)), (PropId::JustifySelf, usize::from(vertical))] {
        if ext(base, id).is_some_and(|s| s.rsplit(' ').next() == Some("anchor-center")) {
            follows[axis] = AnchorReads::Center;
        }
    }
    let anchor = found.map(|f| AnchorScroll { anchor: f.id, reads: follows });
    let nested_scroll = found.is_some_and(|f| f.scrollers.iter().any(Option::is_some));
    Some(Anchored { origin: area_origin, size: Size::new(cb.width, cb.height), style: resolved, placement, scrolls, hidden, anchor, nested_scroll })
}

/// A longhand that takes anchor functions.
#[derive(Clone, Copy)]
enum Slot {
    Inset(usize),
    Margin(usize),
    /// 0: the size, 1: its minimum, 2: its maximum; along x or y.
    Size(u8, bool),
}

impl Slot {
    fn of(id: PropId) -> Option<Self> {
        use PropId as P;
        Some(match id {
            P::Top => Self::Inset(TOP),
            P::Right => Self::Inset(RIGHT),
            P::Bottom => Self::Inset(BOTTOM),
            P::Left => Self::Inset(LEFT),
            P::MarginTop => Self::Margin(TOP),
            P::MarginRight => Self::Margin(RIGHT),
            P::MarginBottom => Self::Margin(BOTTOM),
            P::MarginLeft => Self::Margin(LEFT),
            P::Width => Self::Size(0, true),
            P::Height => Self::Size(0, false),
            P::MinWidth => Self::Size(1, true),
            P::MinHeight => Self::Size(1, false),
            P::MaxWidth => Self::Size(2, true),
            P::MaxHeight => Self::Size(2, false),
            _ => return None,
        })
    }

    fn flipped(self, sides: [usize; 4]) -> Self {
        match self {
            Self::Inset(s) => Self::Inset(sides[s]),
            Self::Margin(s) => Self::Margin(sides[s]),
            Self::Size(kind, x) => Self::Size(kind, x != is_x(sides[TOP])),
        }
    }

    fn is_x(self) -> bool {
        match self {
            Self::Inset(s) | Self::Margin(s) => is_x(s),
            Self::Size(_, x) => x,
        }
    }

    /// What a percentage in the property resolves against.
    fn basis(self, cb: Size, ws: WritingSpace) -> f32 {
        match self {
            Self::Margin(_) => if ws.inline_is_y() { cb.height } else { cb.width },
            _ if self.is_x() => cb.width,
            _ => cb.height,
        }
    }

    /// Stores the resolved value; `None` is the initial one.
    fn set(self, style: &mut ComputedStyle, px: Option<f32>) {
        let bs = &mut style.box_style;
        let value = px.map(|v| if matches!(self, Self::Size(..)) { v.max(0.0) } else { v })
            .map_or(LengthOrAuto::Auto, |v| LengthOrAuto::Length(LengthPercentage::Px(v)));
        match self {
            Self::Inset(s) => *bs.pos_mut().inset.side_mut(s) = value,
            Self::Margin(s) => {
                *bs.margin.side_mut(s) = if px.is_some() { value } else { LengthOrAuto::Length(LengthPercentage::ZERO) };
            }
            Self::Size(0, true) => bs.width = value,
            Self::Size(0, false) => bs.height = value,
            Self::Size(1, true) => bs.limits_mut().min_width = value,
            Self::Size(1, false) => bs.limits_mut().min_height = value,
            Self::Size(_, true) => bs.limits_mut().max_width = value,
            Self::Size(_, false) => bs.limits_mut().max_height = value,
        }
    }
}

fn edge(r: Rect, side: usize) -> f32 {
    match side {
        TOP => r.y,
        RIGHT => r.right(),
        BOTTOM => r.bottom(),
        _ => r.x,
    }
}

/// The inset `to` of a containing block of size `cb` that reaches the side of
/// `anchor` an `anchor()` in the inset `from` names; `None` when the side does
/// not lie on that property's axis.
#[allow(clippy::too_many_arguments)]
fn inset_to(
    side: AnchorSide,
    anchor: Rect,
    from: usize,
    to: usize,
    sides: [usize; 4],
    cb: Size,
    cb_ws: WritingSpace,
    own_ws: WritingSpace,
) -> Option<f32> {
    use AnchorSide as S;
    let x = is_x(from);
    let at = |s: usize| (is_x(s) == x).then(|| edge(anchor, sides[s]));
    let between = |fraction: f32| {
        let start = start_side(cb_ws, x);
        let (a, b) = (at(start)?, at(opposite(start))?);
        Some(a + (b - a) * fraction)
    };
    let position = match side {
        S::Top => at(TOP),
        S::Right => at(RIGHT),
        S::Bottom => at(BOTTOM),
        S::Left => at(LEFT),
        S::Inside => at(from),
        S::Outside => at(opposite(from)),
        S::Start => between(0.0),
        S::End => between(1.0),
        S::SelfStart => at(start_side(own_ws, x)),
        S::SelfEnd => at(opposite(start_side(own_ws, x))),
        S::Center => between(0.5),
        S::Fraction(f) => between(f),
    }?;
    Some(match to {
        TOP | LEFT => position,
        BOTTOM => cb.height - position,
        _ => cb.width - position,
    })
}

/// The length `anchor-size()` reads off `anchor` in the property `from`, taken
/// across to the other axis by a tactic that swaps them.
fn anchor_length(
    dimension: Option<AnchorDimension>,
    anchor: Rect,
    from: Slot,
    sides: [usize; 4],
    cb_ws: WritingSpace,
    own_ws: WritingSpace,
) -> f32 {
    use AnchorDimension as D;
    let x = match dimension {
        None => from.is_x(),
        Some(D::Width) => true,
        Some(D::Height) => false,
        Some(D::Block) => cb_ws.inline_is_y(),
        Some(D::Inline) => !cb_ws.inline_is_y(),
        Some(D::SelfBlock) => own_ws.inline_is_y(),
        Some(D::SelfInline) => !own_ws.inline_is_y(),
    };
    if x != is_x(sides[TOP]) { anchor.width } else { anchor.height }
}

/// The first and last of the three tracks (0: before the anchor, 1: the anchor,
/// 2: after it) an area spans along one physical axis.
pub(crate) type Tracks = (u8, u8);

pub(crate) fn area_box([tx, ty]: [Tracks; 2], cb: Rect, anchor: Rect) -> Rect {
    let (x0, x1) = track_span(tx, cb.x, cb.right(), anchor.x, anchor.right());
    let (y0, y1) = track_span(ty, cb.y, cb.bottom(), anchor.y, anchor.bottom());
    Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

/// Keep an overflowing aligned box inside its containing block, or at its
/// start edge if even the full containing block cannot hold it.
pub(crate) fn keep_inside(at: f32, outer: f32, low: f32, high: f32, reversed: bool) -> f32 {
    if outer > high - low {
        if reversed { high - outer } else { low }
    } else {
        at.clamp(low, (high - outer).max(low))
    }
}

/// §3.1.1: the grid lines are the containing block's edges and the anchor's, the
/// outer ones pushed out to include an anchor that sticks out.
fn track_span((first, last): Tracks, cb_start: f32, cb_end: f32, a_start: f32, a_end: f32) -> (f32, f32) {
    let a_end = a_end.max(a_start);
    let lines = [cb_start.min(a_start), a_start, a_end, cb_end.max(a_end)];
    (lines[first as usize], lines[last as usize + 1])
}

/// §3.1.2: `normal` aligns toward the anchor, centers in the anchor's track, and
/// `anchor-center`s an area spanning all three.
pub(crate) fn track_align(t: Tracks) -> AreaAlign {
    match t {
        (0, 2) => AreaAlign::AnchorCenter,
        (1, 1) => AreaAlign::Factor(0.5),
        (0, _) => AreaAlign::Factor(1.0),
        _ => AreaAlign::Factor(0.0),
    }
}

/// §4.5.1 try tactics on an area's x and y tracks, by the permutation of sides.
fn flip_tracks(tracks: [Tracks; 2], sides: [usize; 4]) -> [Tracks; 2] {
    [LEFT, TOP].map(|low| {
        // The side that becomes this axis's low edge, and so the source tracks.
        let source = sides.iter().position(|&s| s == low).unwrap_or(low);
        let (a, b) = tracks[usize::from(!is_x(source))];
        if source == LEFT || source == TOP { (a, b) } else { (2 - b, 2 - a) }
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Region {
    Start,
    SpanStart,
    Center,
    SpanEnd,
    End,
    All,
}

/// Which axis a keyword names: a physical one, a logical one of a writing mode, or
/// either (resolved by its slot).
#[derive(Clone, Copy, PartialEq)]
enum KwAxis {
    X,
    Y,
    Block,
    Inline,
    Slot,
    Any,
}

/// One keyword: its axis, its region, whether `start` is the low physical edge (for a
/// physical keyword) and whether its logical axes and directions are the box's own.
#[derive(Clone, Copy)]
struct Kw {
    axis: KwAxis,
    region: Region,
    own: bool,
    physical_low: Option<bool>,
}

fn keyword(w: &str) -> Option<Kw> {
    let (span, core) = match w.strip_prefix("span-") {
        Some(c) => (true, c),
        None => (false, w),
    };
    let (own, core) = match core.strip_prefix("self-") {
        Some(c) => (true, c),
        None => (false, core),
    };
    let side = |start: bool| match (start, span) {
        (true, false) => Region::Start,
        (true, true) => Region::SpanStart,
        (false, false) => Region::End,
        (false, true) => Region::SpanEnd,
    };
    let kw = |axis, start: bool, physical_low| Some(Kw { axis, region: side(start), own, physical_low });
    match core {
        "all" if span && !own => Some(Kw { axis: KwAxis::Any, region: Region::All, own, physical_low: None }),
        "center" if !span && !own => Some(Kw { axis: KwAxis::Any, region: Region::Center, own, physical_low: None }),
        "left" | "right" if !own => kw(KwAxis::X, true, Some(core == "left")),
        "top" | "bottom" if !own => kw(KwAxis::Y, true, Some(core == "top")),
        "x-start" | "x-end" => kw(KwAxis::X, core == "x-start", None),
        "y-start" | "y-end" => kw(KwAxis::Y, core == "y-start", None),
        "block-start" | "block-end" => kw(KwAxis::Block, core == "block-start", None),
        "inline-start" | "inline-end" => kw(KwAxis::Inline, core == "inline-start", None),
        "start" | "end" => kw(KwAxis::Slot, core == "start", None),
        _ => None,
    }
}

/// The tracks a computed `position-area` selects along x and y.
fn area_tracks(value: &str, cb: WritingSpace, own: WritingSpace) -> Option<[Tracks; 2]> {
    let kws: Vec<Kw> = value.split(' ').map(keyword).collect::<Option<_>>()?;
    let block_is_x = |ws: WritingSpace| ws.inline_is_y();
    // The physical axis (true: x) a keyword names in slot `slot` (0: block, 1: inline).
    let phys = |k: &Kw, slot: usize| -> Option<bool> {
        let ws = if k.own { own } else { cb };
        match k.axis {
            KwAxis::X => Some(true),
            KwAxis::Y => Some(false),
            KwAxis::Block => Some(block_is_x(ws)),
            KwAxis::Inline => Some(!block_is_x(ws)),
            KwAxis::Slot => Some(block_is_x(ws) == (slot == 0)),
            KwAxis::Any => None,
        }
    };
    let all = Kw { axis: KwAxis::Any, region: Region::All, own: false, physical_low: None };
    let (a, b) = match kws.as_slice() {
        [k] if matches!(k.axis, KwAxis::Slot | KwAxis::Any) => (*k, *k),
        [k] => (*k, all),
        [a, b] => (*a, *b),
        _ => return None,
    };
    // Slot 0 holds the horizontal or block keyword. A keyword that fits either axis
    // takes the one the other leaves.
    let (ax, bx) = match (phys(&a, 0), phys(&b, 1)) {
        (Some(x), Some(y)) if x == y => return None,
        (Some(x), _) => (x, !x),
        (None, Some(x)) => (!x, x),
        (None, None) => {
            let x = block_is_x(cb);
            (x, !x)
        }
    };
    let tracks = |k: &Kw, x: bool| -> Tracks {
        let ws = if k.own { own } else { cb };
        let start_low = k.physical_low.unwrap_or_else(|| !start_at_max(ws, x));
        let (lo, hi) = if start_low { ((0, 0), (2, 2)) } else { ((2, 2), (0, 0)) };
        match k.region {
            Region::All => (0, 2),
            Region::Center => (1, 1),
            Region::Start => lo,
            Region::End => hi,
            Region::SpanStart => if start_low { (0, 1) } else { (1, 2) },
            Region::SpanEnd => if start_low { (1, 2) } else { (0, 1) },
        }
    };
    let (ta, tb) = (tracks(&a, ax), tracks(&b, bx));
    Some(if ax { [ta, tb] } else { [tb, ta] })
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{Direction, WritingMode};

    fn ws(mode: WritingMode, dir: Direction) -> WritingSpace {
        WritingSpace::new(mode, dir)
    }

    #[test]
    fn position_area_keywords_select_physical_tracks() {
        let htb = ws(WritingMode::HorizontalTb, Direction::Ltr);
        let rtl = ws(WritingMode::HorizontalTb, Direction::Rtl);
        let vrl = ws(WritingMode::VerticalRl, Direction::Ltr);
        let t = |v: &str, cb, own| area_tracks(v, cb, own);
        assert_eq!(t("left top", htb, htb), Some([(0, 0), (0, 0)]));
        assert_eq!(t("center span-y-end", htb, htb), Some([(1, 1), (1, 2)]));
        assert_eq!(t("left", htb, htb), Some([(0, 0), (0, 2)]));
        assert_eq!(t("span-all", htb, htb), Some([(0, 2), (0, 2)]));
        assert_eq!(t("center", htb, htb), Some([(1, 1), (1, 1)]));
        // `start end`: block start, inline end, in the containing block's writing mode.
        assert_eq!(t("start end", htb, htb), Some([(2, 2), (0, 0)]));
        assert_eq!(t("start end", rtl, htb), Some([(0, 0), (0, 0)]));
        assert_eq!(t("start end", vrl, htb), Some([(2, 2), (2, 2)]));
        assert_eq!(t("block-start", htb, htb), Some([(0, 2), (0, 0)]));
        assert_eq!(t("span-self-inline-end", htb, rtl), Some([(0, 1), (0, 2)]));
        assert_eq!(t("x-end", rtl, htb), Some([(0, 0), (0, 2)]));
        assert_eq!(t("left left", htb, htb), None);
    }

    /// WPT `scrollable-containing-block-position-area`.
    #[test]
    fn position_area_spans_the_scrollable_area_of_a_scroll_container() {
        use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
        use makepad_web_css::{ComputedStyle, Display, LengthOrAuto, Overflow, Position};
        use makepad_web_types::FixedTextMeasurer;
        let block = |w: f32, h: f32| {
            let mut s = ComputedStyle::default();
            s.box_style.display = Display::Block;
            s.box_style.width = LengthOrAuto::px(w);
            s.box_style.height = LengthOrAuto::px(h);
            s
        };
        let mut scroller = block(80., 80.);
        scroller.box_style.position = Position::Relative;
        (scroller.box_style.overflow_x, scroller.box_style.overflow_y) = (Overflow::Hidden, Overflow::Hidden);
        let mut anchor = block(50., 50.);
        anchor.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::AnchorName, Some("--a".into()));
        let mut target = ComputedStyle::default();
        target.box_style.display = Display::Block;
        target.box_style.position = Position::Absolute;
        let full = LengthOrAuto::Length(makepad_web_css::LengthPercentage::Percent(100.));
        (target.box_style.width, target.box_style.height) = (full.clone(), full);
        let ext = target.box_style.ext.get_or_insert_with(Default::default);
        ext.set_extra(PropId::PositionAnchor, Some("--a".into()));
        // A default anchor alone takes the scrollable area too (WPT
        // `scrollable-containing-block-validity`).
        for area in [Some("span-all"), None] {
            let mut target = target.clone();
            target.box_style.ext.as_mut().unwrap().set_extra(PropId::PositionArea, area.map(Into::into));
            let root = LayoutInputNode::element(0, "div", scroller.clone(), vec![
                LayoutInputNode::element(1, "div", block(200., 180.), vec![LayoutInputNode::element(2, "div", anchor.clone(), vec![])]),
                LayoutInputNode::element(3, "div", target, vec![]),
            ]);
            let tree = compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer);
            let placed = tree.border_box(LayoutNodeId(3)).unwrap();
            assert_eq!((placed.width, placed.height), (200., 180.), "{area:?}");
        }
        // RTL expands the area to the left. A relative shift moves the anchor
        // but leaves the extent of the scrollable containing block unchanged.
        Arc::make_mut(&mut scroller.inherited).direction = Direction::Rtl;
        let mut filler = block(200., 180.);
        filler.box_style.position = Position::Relative;
        filler.box_style.pos_mut().inset.left = LengthOrAuto::px(30.);
        filler.box_style.pos_mut().inset.top = LengthOrAuto::px(40.);
        target.box_style.pos_mut().inset.top = LengthOrAuto::px(0.);
        target.box_style.pos_mut().inset.left = LengthOrAuto::px(0.);
        let root = LayoutInputNode::element(0, "div", scroller, vec![
            LayoutInputNode::element(1, "div", filler, vec![LayoutInputNode::element(2, "div", anchor, vec![])]),
            LayoutInputNode::element(3, "div", target, vec![]),
        ]);
        let tree = compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer);
        assert_eq!(tree.border_box(LayoutNodeId(3)).unwrap(), Rect::new(-120., 0., 200., 180.));
    }

    /// WPT `position-area-align-justify`: a 300px containing block, a 100px anchor at
    /// (100, 100) and a 10px box with insets 10 15 20 25.
    #[test]
    fn position_area_places_and_aligns_against_the_anchor() {
        use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
        use makepad_web_css::{ComputedStyle, Display, LengthOrAuto, Position};
        use makepad_web_types::FixedTextMeasurer;
        let px = LengthOrAuto::px;
        let abs = |w: f32, h: f32| {
            let mut s = ComputedStyle::default();
            s.box_style.display = Display::Block;
            s.box_style.position = Position::Absolute;
            s.box_style.width = px(w);
            s.box_style.height = px(h);
            s
        };
        let mut anchor = abs(100., 100.);
        anchor.box_style.pos_mut().inset.top = px(100.);
        anchor.box_style.pos_mut().inset.left = px(100.);
        anchor.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::AnchorName, Some("--a".into()));
        let mut cb = ComputedStyle::default();
        cb.box_style.display = Display::Block;
        cb.box_style.position = Position::Relative;
        cb.box_style.width = px(300.);
        cb.box_style.height = px(300.);
        for (area, expected) in [
            ("span-all", Point::new(145., 145.)),
            ("left top", Point::new(75., 70.)),
            ("center top", Point::new(150., 70.)),
            ("right bottom", Point::new(225., 210.)),
            ("span-left top", Point::new(175., 70.)),
            ("left span-bottom", Point::new(75., 110.)),
            ("none", Point::new(25., 10.)),
        ] {
            let mut target = abs(10., 10.);
            let inset = &mut target.box_style.pos_mut().inset;
            (inset.top, inset.right, inset.bottom, inset.left) = (px(10.), px(15.), px(20.), px(25.));
            let ext = target.box_style.ext.get_or_insert_with(Default::default);
            ext.set_extra(PropId::PositionAnchor, Some("--a".into()));
            ext.set_extra(PropId::PositionArea, Some(area.into()));
            // The anchor is an earlier out-of-flow sibling, so it is placed first.
            let root = LayoutInputNode::element(0, "div", cb.clone(), vec![
                LayoutInputNode::element(1, "div", anchor.clone(), vec![]),
                LayoutInputNode::element(2, "div", target, vec![]),
            ]);
            let tree = compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer);
            assert_eq!(tree.border_box(LayoutNodeId(2)).unwrap(), Rect::new(expected.x, expected.y, 10., 10.), "{area}");
        }
        // The RTL initial containing block can extend left for an absolute
        // box. A fixed box can use only the overflow supplied by the root.
        cb.box_style.position = Position::Static;
        Arc::make_mut(&mut cb.inherited).direction = Direction::Rtl;
        for (position, root_width, expected) in [(Position::Absolute, 300., -50.),
            (Position::Fixed, 300., 0.), (Position::Fixed, 360., -50.)] {
            cb.box_style.width = px(root_width);
            let mut target = abs(150., 10.);
            target.box_style.position = position;
            let ext = target.box_style.ext.get_or_insert_with(Default::default);
            ext.set_extra(PropId::PositionAnchor, Some("--a".into()));
            ext.set_extra(PropId::PositionArea, Some("left center".into()));
            let root = LayoutInputNode::element(0, "div", cb.clone(), vec![
                LayoutInputNode::element(1, "div", anchor.clone(), vec![]),
                LayoutInputNode::element(2, "div", target, vec![]),
            ]);
            let tree = compute_layout(&root, Size::new(300., 300.), &mut FixedTextMeasurer);
            assert_eq!(tree.border_box(LayoutNodeId(2)).unwrap().x, expected, "{position:?} {root_width}");
        }
    }

    #[test]
    fn try_tactics_flip_area_tracks_and_list_their_options() {
        let htb = ws(WritingMode::HorizontalTb, Direction::Ltr);
        let rtl = ws(WritingMode::HorizontalTb, Direction::Rtl);
        let flip = |tracks, cb, tactics: &[Tactic]| flip_tracks(tracks, permutation(tactics, cb));
        let top_left = [(0, 0), (0, 0)];
        assert_eq!(flip(top_left, htb, &[Tactic::Inline]), [(2, 2), (0, 0)]);
        assert_eq!(flip(top_left, htb, &[Tactic::Block]), [(0, 0), (2, 2)]);
        assert_eq!(flip([(0, 1), (2, 2)], htb, &[Tactic::Start]), [(2, 2), (0, 1)]);
        // RTL: `top left` is block-start inline-end; flip-start makes it inline-start block-end.
        assert_eq!(flip(top_left, rtl, &[Tactic::Start]), [(2, 2), (2, 2)]);
        // Tactics apply in the order written.
        assert_ne!(permutation(&[Tactic::X, Tactic::Start], htb), permutation(&[Tactic::Start, Tactic::X], htb));
        let mut s = ComputedStyle::default();
        s.box_style.ext.get_or_insert_with(Default::default)
            .set_extra(PropId::PositionTryFallbacks, Some("--pf flip-block, left top, flip-inline flip-start".into()));
        assert_eq!(try_options(&s), vec![
            TryOption::Tactics { rule: Some("--pf flip-block".into()), tactics: vec![Tactic::Block] },
            TryOption::Area("left top".into()),
            TryOption::Tactics { rule: None, tactics: vec![Tactic::Inline, Tactic::Start] },
        ]);
    }

    /// WPT `anchor-scope-basic` and `position-area-pseudo-element-implicit-anchor`.
    #[test]
    fn default_anchors_follow_the_dom_ancestors_of_a_box() {
        use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
        use makepad_web_css::{ComputedStyle, Display, LengthOrAuto, Position};
        use makepad_web_types::FixedTextMeasurer;
        let px = LengthOrAuto::px;
        let block = |position: Position, set: &[(PropId, &str)]| {
            let mut s = ComputedStyle::default();
            s.box_style.display = Display::Block;
            s.box_style.position = position;
            (s.box_style.width, s.box_style.height) = (px(10.), px(10.));
            for &(id, value) in set {
                s.box_style.ext.get_or_insert_with(Default::default).set_extra(id, Some(value.into()));
            }
            s
        };
        let at = |left: f32, set: &[(PropId, &str)]| {
            let mut s = block(Position::Absolute, set);
            (s.box_style.pos_mut().inset.left, s.box_style.pos_mut().inset.top) = (px(left), px(0.));
            s
        };
        let area = (PropId::PositionArea, "right bottom");
        let mut cb = block(Position::Relative, &[]);
        (cb.box_style.width, cb.box_style.height) = (px(300.), px(300.));
        // An out-of-flow anchor under a scoping element stays hidden from outside it.
        let name = (PropId::AnchorName, "--a");
        let scoped = LayoutInputNode::element(2, "div", block(Position::Static, &[(PropId::AnchorScope, "--a")]),
            vec![LayoutInputNode::element(3, "div", at(40., &[name]), vec![])]);
        let root = LayoutInputNode::element(0, "div", cb.clone(), vec![
            LayoutInputNode::element(1, "div", at(20., &[name]), vec![]),
            scoped,
            LayoutInputNode::element(4, "div", block(Position::Absolute, &[(PropId::PositionAnchor, "--a"), area]), vec![]),
        ]);
        let tree = compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer);
        assert_eq!(tree.border_box(LayoutNodeId(4)).unwrap(), Rect::new(30., 10., 10., 10.));
        // A scope still encloses its own anchors after display:contents is flattened.
        let target = || block(Position::Absolute, &[(PropId::PositionAnchor, "--a"), area]);
        let mut contents = block(Position::Static, &[(PropId::AnchorScope, "--a")]);
        contents.box_style.display = Display::Contents;
        let root = LayoutInputNode::element(0, "div", cb.clone(), vec![
            LayoutInputNode::element(1, "div", at(20., &[name]), vec![]),
            LayoutInputNode::element(2, "div", contents, vec![
                LayoutInputNode::element(3, "div", block(Position::Static, &[name]), vec![]),
                LayoutInputNode::element(4, "div", target(), vec![]),
            ]),
            LayoutInputNode::element(5, "div", target(), vec![]),
        ]);
        let tree = compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer);
        assert_eq!(tree.border_box(LayoutNodeId(4)).unwrap(), Rect::new(10., 10., 10., 10.));
        assert_eq!(tree.border_box(LayoutNodeId(5)).unwrap(), Rect::new(30., 10., 10., 10.));
        // A generated box's implicit anchor is its originating element, for `auto`
        // and for `normal` beside an area.
        for anchor in ["auto", "normal"] {
            let pseudo = block(Position::Absolute, &[(PropId::PositionAnchor, anchor), area]);
            let origin = LayoutInputNode::element(1, "div", block(Position::Static, &[]),
                vec![LayoutInputNode::element(GENERATED_IDS, "::after", pseudo, vec![])]);
            let root = LayoutInputNode::element(0, "div", cb.clone(), vec![origin]);
            let tree = compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer);
            assert_eq!(tree.border_box(LayoutNodeId(GENERATED_IDS)).unwrap(), Rect::new(10., 10., 10., 10.), "{anchor}");
        }
    }

    #[test]
    fn position_area_lines_grow_around_an_outside_anchor() {
        assert_eq!(track_span((0, 0), 0., 400., -200., -100.), (-200., -200.));
        assert_eq!(track_span((2, 2), 0., 400., -200., -100.), (-100., 400.));
        assert_eq!(track_span((0, 1), 0., 400., 500., 600.), (0., 600.));
        assert_eq!(track_span((2, 2), 0., 400., 500., 600.), (600., 600.));
        assert_eq!(track_align((0, 1)), AreaAlign::Factor(1.0));
        assert_eq!(track_align((1, 2)), AreaAlign::Factor(0.0));
        assert_eq!(track_align((0, 2)), AreaAlign::AnchorCenter);
    }
}
