//! Scroll compensation for anchored boxes (CSS Anchor Positioning 1 §3.5).
//! Layout places a box against its default anchor with every scroll container
//! at rest; [`PaintableTree::sticky_offset`] moves it by what has scrolled
//! since, for paint, hit testing and geometry queries alike.
#![forbid(unsafe_code)]

use crate::anchor_pos::{area_box, keep_inside, track_align, Anchored, AreaAlign, Tracks};
use crate::input::LayoutNodeId;
use crate::paintable::{Frag, PaintNode, PaintableTree};
use crate::sizing::{box_edges, clamp, content_size, min_max};
use makepad_web_css::{AlignSelf, ComputedStyle, JustifySelf, LengthOrAuto, Overflow, WritingSpace};
use makepad_web_types::{Point, Rect};

/// How a box's position reads its default anchor in one axis.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnchorReads {
    #[default]
    No,
    /// An edge of the box moves with the anchor.
    Edge,
    /// `anchor-center`, which also keeps the box in its containing block.
    Center,
}

/// What an anchored box follows as scroll containers move, as layout resolved it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnchorScroll {
    /// The default anchor.
    pub anchor: LayoutNodeId,
    /// The x and y axes' dependence on it.
    pub reads: [AnchorReads; 2],
}

/// Options that can follow a scrolled anchor without laying out descendants.
/// Inset options can change the axes that read the anchor. An area also
/// changes its percentage basis and the available room for alignment.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ScrollOption {
    Insets(Point, [AnchorReads; 2]),
    Area([Tracks; 2], Rect),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ScrollTries {
    options: Vec<ScrollOption>,
    cb: Rect,
    ws: WritingSpace,
    viewport: bool,
    resize: bool,
    initial: Rect,
    current: usize,
    offset: Point,
    fits: bool,
}

impl ScrollTries {
    pub(crate) fn new(f: &Frag<'_>, a: &Anchored, origin: Point, ws: WritingSpace, viewport: bool) -> Option<Box<Self>> {
        let mut tries = Self {
            options: Vec::new(), cb: a.placement.as_ref()?.grid, ws, viewport, resize: false,
            initial: Rect::default(), current: 0, offset: Point::ZERO, fits: false,
        };
        tries.push(f, &f.style, a, origin).then(|| Box::new(tries))
    }

    pub(crate) fn push(&mut self, f: &Frag<'_>, style: &ComputedStyle, a: &Anchored, origin: Point) -> bool {
        let (Some(anchor), Some(base), Some(place)) = (a.anchor, f.anchor_scroll, &a.placement) else { return false };
        let (old, bs) = (&f.style.box_style, &style.box_style);
        if anchor.anchor != base.anchor || bs.width != old.width || bs.height != old.height || bs.limits != old.limits
            || bs.margin != old.margin
        {
            return false;
        }
        let cb = self.cb;
        if let Some(tracks) = place.tracks {
            // Fixed-size boxes can move with their subtree. A percentage or
            // stretched size can change independently only for an empty box.
            let limits = &bs.limits;
            let lengths = [&bs.width, &bs.height, &limits.min_width, &limits.min_height, &limits.max_width, &limits.max_height];
            let (inline, block) = if self.ws.inline_is_y() { (&bs.height, &bs.width) } else { (&bs.width, &bs.height) };
            let resize = inline.is_auto() || block.is_auto() || lengths.iter().any(|v| v.has_percent());
            if !matches!(bs.align_self, AlignSelf::Auto | AlignSelf::Normal | AlignSelf::Stretch)
                || !matches!(bs.grid.justify_self, JustifySelf::Auto | JustifySelf::Normal | JustifySelf::Stretch)
                || inline.is_auto() && bs.grid.justify_self != JustifySelf::Stretch
                || block.is_auto() && bs.align_self != AlignSelf::Stretch
                || lengths.iter().any(|v| !matches!(v, LengthOrAuto::Length(_) | LengthOrAuto::Auto))
                || (0..4).any(|s| !bs.pos.inset.side(s).is_auto() || bs.padding.side(s).has_percent()
                    || bs.margin.side(s).is_auto() || bs.margin.side(s).has_percent()
                    || resize && bs.margin.side(s).resolve(0.) != Some(0.))
                || resize && (!self.options.is_empty() && !self.resize
                    || !f.children.is_empty() || !f.lines.is_empty() || !f.abs.is_empty()
                    || f.content != crate::paintable::PaintContent::Box || limits.aspect_ratio.effective(None).is_some())
            {
                return false;
            }
            let mut r = place.anchor;
            r.x += a.origin.x - origin.x;
            r.y += a.origin.y - origin.y;
            self.resize = resize;
            self.options.push(ScrollOption::Area(tracks, r));
            return true;
        }
        if self.resize || anchor.reads.contains(&AnchorReads::Center)
            || bs.width.resolve(cb.width).is_none() || bs.height.resolve(cb.height).is_none()
        {
            return false;
        }
        let at = |start, end, room: f32, unchanged, pos| match (start, end) {
            (Some(lo), None) => Some(lo),
            (None, Some(hi)) => Some(room - hi),
            (None, None) if unchanged => Some(pos),
            _ => None,
        };
        let (a, b) = (&old.pos.inset, &bs.pos.inset);
        let x = at(b.left.resolve(cb.width), b.right.resolve(cb.width), cb.width - f.size.width - f.margin.horizontal(),
            a.left == b.left && a.right == b.right, f.pos.x - f.margin.left);
        let y = at(b.top.resolve(cb.height), b.bottom.resolve(cb.height), cb.height - f.size.height - f.margin.vertical(),
            a.top == b.top && a.bottom == b.bottom, f.pos.y - f.margin.top);
        let (Some(x), Some(y)) = (x, y) else { return false };
        self.options.push(ScrollOption::Insets(Point::new(x + cb.x, y + cb.y), anchor.reads));
        true
    }

    pub(crate) fn select_last(&mut self) {
        self.current = self.options.len() - 1;
    }

    pub(crate) fn record(&mut self, f: &Frag<'_>, at: Point, fits: bool) {
        self.initial = Rect::new(at.x + f.pos.x - f.margin.left, at.y + f.pos.y - f.margin.top,
            f.size.width + f.margin.horizontal(), f.size.height + f.margin.vertical());
        self.fits = fits;
    }

    /// The margin box and whether it fits the option's inset-modified CB.
    fn geometry(&self, style: &ComputedStyle, option: ScrollOption, motion: Point) -> (Rect, bool) {
        const EPS: f32 = 0.01;
        let cb = self.cb;
        let (r, area) = match option {
            ScrollOption::Insets(p, reads) => {
                let x = p.x + if reads[0] == AnchorReads::Edge { motion.x } else { 0. };
                let y = p.y + if reads[1] == AnchorReads::Edge { motion.y } else { 0. };
                (Rect { x, y, ..self.initial }, cb)
            }
            ScrollOption::Area(tracks, mut anchor) => {
                anchor.x += motion.x;
                anchor.y += motion.y;
                let area = area_box(tracks, cb, anchor);
                let bs = &style.box_style;
                let limits = &bs.limits;
                let (w, h) = if self.resize {
                    let e = box_edges(style, 0.);
                    let span = |size, min, max, extent, pb| {
                        let sizing = limits.box_sizing;
                        let (min, max) = min_max(min, max, Some(extent), pb, sizing);
                        let size = content_size(size, Some(extent), pb, sizing).unwrap_or_else(|| (extent - pb).max(0.));
                        clamp(size, min, max) + pb
                    };
                    (span(&bs.width, &limits.min_width, &limits.max_width, area.width, e.pb_width()),
                        span(&bs.height, &limits.min_height, &limits.max_height, area.height, e.pb_height()))
                } else {
                    (self.initial.width, self.initial.height)
                };
                let axis = |vertical: bool, start: f32, extent: f32, low: f32, high: f32, size: f32| {
                    let at = match track_align(tracks[usize::from(vertical)]) {
                        AreaAlign::Factor(f) => start + f * (extent - size),
                        AreaAlign::AnchorCenter => (low + high - size) * 0.5,
                    };
                    let reverse = crate::writing_flex_pos::start_at_max(self.ws, !vertical);
                    let (lo, hi) = if vertical { (cb.y, cb.bottom()) } else { (cb.x, cb.right()) };
                    keep_inside(at, size, low.min(lo), high.max(hi), reverse)
                };
                let x = axis(false, area.x, area.width, anchor.x, anchor.right(), w);
                let y = axis(true, area.y, area.height, anchor.y, anchor.bottom(), h);
                (Rect::new(x, y, w, h), area)
            }
        };
        let fits = r.x >= area.x - EPS && r.right() <= area.right() + EPS
            && r.y >= area.y - EPS && r.bottom() <= area.bottom() + EPS;
        (r, fits)
    }

    fn select(&self, style: &ComputedStyle, motion: Point) -> (usize, Rect, bool) {
        let (current, fits) = self.geometry(style, self.options[self.current], motion);
        if !fits {
            for (i, &option) in self.options.iter().enumerate() {
                if i == self.current { continue; }
                let (candidate, fits) = self.geometry(style, option, motion);
                if fits { return (i, candidate, true); }
            }
        }
        (self.current, current, fits)
    }
}

impl PaintNode {
    /// What layout resolved for an anchored box.
    pub fn anchor_scroll(&self) -> Option<AnchorScroll> {
        self.rare.as_deref()?.anchor_scroll
    }

    fn scroll_tries(&self) -> Option<&ScrollTries> {
        self.rare.as_deref()?.scroll_tries.as_deref()
    }

    /// The selected option's fit after scrolling, when evaluated by layout.
    pub fn anchor_fits(&self) -> Option<bool> {
        self.scroll_tries().map(|options| options.fits)
    }

    /// The scroll offset along the axes this box can scroll.
    pub fn effective_scroll_offset(&self) -> Point {
        let bs = &self.style.box_style;
        let scrollable = |o| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
        Point::new(
            if scrollable(bs.overflow_x) { self.scroll_offset.x } else { 0.0 },
            if scrollable(bs.overflow_y) { self.scroll_offset.y } else { 0.0 },
        )
    }
}

/// The shift along one axis of a box of `size` at `at`, whose anchor's center has
/// gone from `center` by `moved`, within the containing block from `start`.
fn shift(reads: AnchorReads, at: f32, size: f32, center: f32, moved: f32, (start, extent): (f32, f32)) -> f32 {
    match reads {
        AnchorReads::No => 0.0,
        AnchorReads::Center if size <= extent => (center + moved - size * 0.5).min(start + extent - size).max(start) - at,
        AnchorReads::Edge | AnchorReads::Center => moved,
    }
}

/// Flatten emits a subtree contiguously. Each scrollport therefore needs only
/// a range into the same list, even with many anchors in nested scrollers.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ScrollIndex {
    by_anchor: Vec<(usize, LayoutNodeId)>,
    ports: std::collections::HashMap<LayoutNodeId, std::ops::Range<usize>>,
    viewport: Vec<LayoutNodeId>,
}

impl PaintableTree {
    /// The default anchor of box `index` (its first fragment).
    pub fn default_anchor(&self, index: usize) -> Option<usize> {
        self.index_of(self.nodes[index].anchor_scroll()?.anchor)
    }

    /// How far the anchor's border box has gone since layout, up to the first box
    /// that also holds box `of`, as the transforms on the way show it. `visit` sees each box on the way, innermost
    /// first, with the anchor's rect as that box's scroll position leaves it.
    pub fn anchor_follow(&self, anchor: usize, of: usize, mut visit: impl FnMut(&PaintNode, Rect)) -> Point {
        // Walk both parent chains to their common suffix once. Local tree
        // splices need not preserve numeric order between parents and children.
        let parents = |index: usize| std::iter::successors(self.nodes[index].parent, |&i| self.nodes[i].parent);
        let mut common = self.nodes[of].parent;
        if common != self.nodes[anchor].parent {
            let (a, b) = (parents(anchor).count(), parents(of).count());
            common = parents(anchor).skip(a.saturating_sub(b)).zip(parents(of).skip(b.saturating_sub(a)))
                .find_map(|(i, j)| (i == j).then_some(i));
        }
        let n = &self.nodes[anchor];
        let own = self.sticky_offset(anchor);
        let mut moved = own;
        let mut rect = Rect::new(n.border_box.x + own.x, n.border_box.y + own.y, n.border_box.width, n.border_box.height);
        let mut cur = n.parent;
        while let Some(a) = cur.filter(|&a| Some(a) != common) {
            let n = &self.nodes[a];
            let scroll = n.effective_scroll_offset();
            rect.x -= scroll.x;
            rect.y -= scroll.y;
            visit(n, rect);
            let sticky = self.sticky_offset(a);
            rect.x += sticky.x;
            rect.y += sticky.y;
            moved = Point::new(moved.x - scroll.x, moved.y - scroll.y);
            // The box's transform turns and scales whatever moved inside it.
            if let Some([xx, yx, xy, yy, ..]) = self.node_transform(a) {
                moved = Point::new(xx * moved.x + xy * moved.y, yx * moved.x + yy * moved.y);
            }
            moved.x += sticky.x;
            moved.y += sticky.y;
            cur = n.parent;
        }
        moved
    }

    /// Whether `index` or a box it is in holds its place as the document scrolls.
    fn in_viewport_fixed(&self, index: usize) -> bool {
        std::iter::successors(Some(index), |&i| self.nodes[i].parent).any(|i| self.is_viewport_fixed(i))
    }

    fn anchor_motion(&self, index: usize, anchor: usize) -> Point {
        let mut moved = self.anchor_follow(anchor, index, |_, _| {});
        // A fixed anchor stays put while the document scrolls under the box; a box
        // that stays put (in the top layer) follows an anchor that scrolls away.
        let scrolled = match (self.in_viewport_fixed(anchor), self.in_viewport_fixed(index)) {
            (true, false) => 1.0,
            (false, true) => -1.0,
            _ => 0.0,
        };
        moved.x += scrolled * self.viewport_scroll.x;
        moved.y += scrolled * self.viewport_scroll.y;
        moved
    }

    pub(crate) fn index_scroll_tries(&mut self) {
        let mut index = ScrollIndex::default();
        for &i in &self.out_of_flow_nodes {
            let node = &self.nodes[i];
            let Some(choices) = node.scroll_tries() else { continue };
            let (Some(id), Some(anchor)) = (node.id, self.default_anchor(i)) else { continue };
            if choices.viewport { index.viewport.push(id); }
            index.by_anchor.push((anchor, id));
        }
        if index.by_anchor.is_empty() { return; }
        index.by_anchor.sort_unstable_by_key(|&(anchor, _)| anchor);
        let mut ends = vec![0; self.nodes.len()];
        for (i, node) in self.nodes.iter().enumerate().rev() {
            let end = ends[i].max(i + 1);
            if let Some(p) = node.parent { ends[p] = ends[p].max(end); }
            let Some(id) = node.id.filter(|_| node.style.box_style.is_scroll_container()) else { continue };
            let start = index.by_anchor.partition_point(|&(a, _)| a <= i);
            let stop = index.by_anchor.partition_point(|&(a, _)| a < end);
            if start < stop { index.ports.insert(id, start..stop); }
        }
        self.scroll_tries = index;
    }

    /// Keep the last successful option while it still fits, or if none fits.
    pub(crate) fn update_scroll_tries(&mut self, port: Option<LayoutNodeId>) {
        let index = &self.scroll_tries;
        let (range, scroller) = if let Some(id) = port {
            let Some(range) = index.ports.get(&id) else { return };
            (range.clone(), self.index_of(id))
        } else {
            (0..index.viewport.len(), None)
        };
        for k in range {
            let id = if port.is_some() { index.by_anchor[k].1 } else { index.viewport[k] };
            let Some(i) = self.index_of(id) else { continue };
            let n = &self.nodes[i];
            // Scrolling an ancestor of the containing block moves both boxes.
            if scroller.is_some_and(|p| n.parent.is_some_and(|cb| cb >= p)) { continue; }
            let (Some(choices), Some(anchor)) = (n.scroll_tries(), self.default_anchor(i)) else { continue };
            let motion = self.anchor_motion(i, anchor);
            let scroll = if choices.viewport { self.viewport_scroll } else { Point::ZERO };
            let moved = Point::new(motion.x - scroll.x, motion.y - scroll.y);
            let (selected, r, fits) = choices.select(&n.style, moved);
            let initial = choices.initial;
            let resize = choices.resize;
            let n = &mut self.nodes[i];
            n.edit_rare_if_some(|rare| {
                if let Some(choices) = &mut rare.scroll_tries {
                    choices.current = selected;
                    choices.offset = Point::new(r.x - initial.x + scroll.x, r.y - initial.y + scroll.y);
                    choices.fits = fits;
                }
            });
            if resize && (r.width != n.border_box.width || r.height != n.border_box.height) {
                // Only an empty area box can resize here. Its padding and
                // borders are definite, and its own overflow is its padding box.
                let edges = box_edges(&n.style, 0.);
                n.border_box.width = r.width;
                n.border_box.height = r.height;
                n.padding_box.width = (r.width - edges.border.horizontal()).max(0.);
                n.padding_box.height = (r.height - edges.border.vertical()).max(0.);
                n.content_box.width = (r.width - edges.pb_width()).max(0.);
                n.content_box.height = (r.height - edges.pb_height()).max(0.);
                n.overflow_rect = n.padding_box;
            }
        }
    }

    /// How far box `index` moves to stay with its default anchor.
    pub(crate) fn anchor_offset(&self, index: usize) -> Point {
        let n = &self.nodes[index];
        if let Some(choices) = n.scroll_tries() { return choices.offset; }
        let Some(AnchorScroll { reads: [x, y], .. }) = n.anchor_scroll() else { return Point::ZERO };
        if x == AnchorReads::No && y == AnchorReads::No {
            return Point::ZERO;
        }
        let (Some(anchor), Some(cb)) = (self.default_anchor(index), n.parent) else { return Point::ZERO };
        let moved = self.anchor_motion(index, anchor);
        if moved == Point::ZERO {
            return Point::ZERO;
        }
        let (b, a, within) = (self.nodes[index].border_box, self.nodes[anchor].border_box, self.nodes[cb].padding_box);
        Point::new(
            shift(x, b.x, b.width, a.x + a.width * 0.5, moved.x, (within.x, within.width)),
            shift(y, b.y, b.height, a.y + a.height * 0.5, moved.y, (within.y, within.height)),
        )
    }
}
