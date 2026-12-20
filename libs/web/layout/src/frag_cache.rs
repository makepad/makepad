#![forbid(unsafe_code)]

//! Cross-frame reuse at independent formatting boundaries. The cache keeps
//! inputs lost when placing a fragment, including the local offsets needed
//! for exact relocation and the identity of generated content.
//!
//! In positioned or column flex subtrees and with [`Reuse::Blocks`] it can reuse a
//! block that shares its parent's formatting context. Such a block reads
//! the context only through its floats and exclusions, which must be
//! absent. The full width of a free band is local to the block and its
//! placement in either direction never enters its layout.
//!
//! In block flow and below row flex items sized without reading their contents
//! the builder can prune predicted hits. Positioned and column flex probes still
//! need full boxes. An item's measurement precedes flex placement. Replay
//! applies the final stretch height and the current line's growth flag.

use crate::bfc::{self, BoxEdges, Constraint, Ctx, Pass};
use crate::box_tree::{BoxKind, BoxNode};
use crate::measure_cache::{self, MeasureKey, MeasureVal};
use crate::paintable::{scroll_overflow_neg, Collapse, Frag, PaintContent};
use crate::{LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_css::{
    AlignItems, BoxStyle, Clear, ComputedStyle, ContainerType, Content, ContentItem, Direction, Display, FlexWrap, Float,
    LengthOrAuto, Overflow, Position, PropId,
    Quotes, Visibility, WritingMode,
};
use makepad_web_types::{EdgeSizes, Point, Size};
use makepad_web_css::FastMap;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

/// The pair returned by the last cached layout. A box updated in place
/// must be dirty unless only its scroll offset changed. Slots, parent links
/// and font indices must remain stable. Mark every
/// changed input, including restyled descendants, generated content and text.
/// IDs must be unique and stable across frames.
/// For insertion, removal or reparenting mark the affected parents too.
/// Layout propagates dirtiness to ancestors. Pass None after a font/metrics
/// change, a local tree splice, or when the dirty set may be incomplete.
#[derive(Clone, Copy)]
pub struct PrevLayout<'a> {
    pub tree: &'a PaintableTree,
    pub cache: &'a LayoutFragCache,
    pub dirty_nodes: &'a HashSet<LayoutNodeId>,
}

/// Derived metadata for one paint tree. Discarding it always gives fresh layout.
#[derive(Default)]
pub struct LayoutFragCache {
    /// Document size before the scrollbar plan reserves any space.
    outer_viewport: Size,
    pub(crate) entries: FastMap<LayoutNodeId, Entry>,
    /// Generated IDs can be reassigned to another owner during a rebuild.
    /// Keep the exact inputs of leaf pseudos by owner and side, sharing
    /// unchanged snapshots. Laid-out text may be transformed or elided.
    pseudos: FastMap<LayoutNodeId, [Option<Arc<LayoutInputNode>>; 2]>,
    pub(crate) local: Vec<Local>,
    pub(crate) fonts: Vec<u32>,
    pub(crate) offsets: Vec<Point>,
}

impl LayoutFragCache {
    /// Number of subtrees copied, excluding hits covered by a larger hit.
    pub fn hits(&self) -> usize { self.entries.values().filter(|e| e.reused).count() }

    /// True for a direct hit, excluding descendants carried by that hit.
    pub fn reused(&self, id: LayoutNodeId) -> bool {
        self.entries.get(&id).is_some_and(|entry| entry.reused)
    }

    /// Whether this frame retained a reusable entry for this independent box.
    pub fn contains(&self, id: LayoutNodeId) -> bool { self.entries.contains_key(&id) }

    /// Recompute the page extent after an overflow-only patch. A reserved
    /// gutter can change the origin or the layout width. The caller must
    /// clamp the viewport offset and deliver any scroll event.
    pub fn refresh_extent(&self, tree: &mut PaintableTree) -> Option<()> {
        let root = tree.root()?;
        if self.local.len() != tree.nodes.len() || self.outer_viewport != tree.viewport
            || root.style.box_style.scrollbar_thickness(&root.style.inherited) != 0.
        { return None; }
        tree.refresh_content_size(self.local[0].flow.margin);
        Some(())
    }

    /// Retire a complete out-of-flow subtree before replacing it in the same
    /// slots and tree orders. No cached ancestor can include a positioned
    /// boundary. Keep offset boundaries shared with adjacent ranges intact.
    pub fn retire_positioned_slots(&mut self, tree: &PaintableTree, slots: &[usize]) {
        for &i in slots {
            if let Some(id) = tree.nodes[i].id {
                self.entries.remove(&id);
                self.pseudos.remove(&id);
            }
        }
    }

    /// Points are written in slot order. Neighbouring slots share a boundary.
    pub(crate) fn offsets_for(&self, nodes: Range<usize>) -> Range<usize> {
        self.local[nodes.start].offset..self.local.get(nodes.end).map_or(self.offsets.len(), |l| l.offset)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FragCacheKey {
    measurement: MeasureKey,
    direction: Direction,
    writing_mode: WritingMode,
    root_font: [u32; 2],
    stretch_adjoin: u8,
    flex_item: bool,
    // Margin trimming and grid/flex resolution can change the supplied edges.
    edges: [[u32; 4]; 3],
    auto: [bool; 4],
    independent: bool,
}

#[derive(Clone)]
pub(crate) struct Entry {
    key: FragCacheKey,
    measurement: MeasureVal,
    mt: Collapse,
    mb: Collapse,
    clearance: bool,
    through: bool,
    flow_height: f32,
    orders: u32,
    pub(crate) reused: bool,
    pub(crate) nodes: Range<usize>,
    pub(crate) fonts: Range<usize>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct ChildFlow {
    pub margin: EdgeSizes,
    pub shift: Point,
    pub end: f32,
    pub hung: Option<f32>,
    pub through: bool,
}

impl ChildFlow {
    pub fn of(f: &Frag<'_>) -> Self {
        Self { margin: f.margin, shift: f.relative_shift, end: f.mb.value(),
            hung: f.hung_inline_max_right, through: f.collapse_through }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct Local {
    pub pos: Point,
    pub border: Point,
    pub padding: EdgeSizes,
    pub flow: ChildFlow,
    pub height: f32,
    pub tail: f32,
    // Per line: origin, then each non-atomic item's origin.
    pub offset: usize,
}

#[derive(Default)]
pub(crate) struct Candidate {
    pub orders: u32,
    pub skip: bool,
    clean: bool,
    flex_item: bool,
    /// Built with its children even when clean. Stretch and positioned
    /// sizing can read them outside a lookup.
    whole: bool,
    /// The font trace of its first layout in this pass.
    laid: Option<Range<usize>>,
}

pub(crate) type Plan = FastMap<LayoutNodeId, Candidate>;

/// Which formatting boundaries can be reused.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reuse {
    Independent,
    /// Also prune blocks sharing the parent's formatting context in ordinary flow.
    Blocks,
}

/// What the passes of one layout call did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayoutWork {
    /// Boxes laid out rather than copied from the last layout. A box laid out again in the
    /// same pass (a measuring probe, a retry) counts each time.
    pub laid_out: usize,
    /// Those outside every absolutely positioned or fixed subtree.
    pub in_flow_laid_out: usize,
    /// Passes that had no last layout to reuse.
    pub full_passes: usize,
    /// Paint fragments copied from the preceding pass, including the roots.
    pub copied: usize,
    /// Disjoint subtrees providing those fragments.
    pub reused_subtrees: usize,
    /// Independent block children left in the live tree by a local edit.
    pub retained_subtrees: usize,
}

impl std::ops::AddAssign for LayoutWork {
    fn add_assign(&mut self, other: Self) {
        self.laid_out += other.laid_out;
        self.in_flow_laid_out += other.in_flow_laid_out;
        self.full_passes += other.full_passes;
        self.copied += other.copied;
        self.reused_subtrees += other.reused_subtrees;
        self.retained_subtrees += other.retained_subtrees;
    }
}

#[derive(Default)]
pub(crate) struct WorkCounter {
    pub work: LayoutWork,
    out_of_flow: u32,
}

impl WorkCounter {
    pub fn begin_box(&mut self, out_of_flow: bool) {
        self.out_of_flow += u32::from(out_of_flow);
        self.work.laid_out += 1;
        self.work.in_flow_laid_out += usize::from(self.out_of_flow == 0);
    }

    pub fn end_box(&mut self, out_of_flow: bool) {
        self.out_of_flow -= u32::from(out_of_flow);
    }
}

pub(crate) struct Frame<'a> {
    pub prev: Option<PrevLayout<'a>>,
    pub plan: Plan,
    pub next: LayoutFragCache,
    pub font_map: Vec<Option<u32>>,
    pub retry: bool,
    pub excluded: usize,
    pub reuse: Reuse,
    pub copied: usize,
    pub reused_subtrees: usize,
    root_font: [u32; 2],
}

impl<'a> Frame<'a> {
    fn same_viewport(a: Size, b: Size) -> bool {
        a.width.to_bits() == b.width.to_bits() && a.height.to_bits() == b.height.to_bits()
    }

    pub fn new(root: &LayoutInputNode, viewport: Size, prev: Option<PrevLayout<'a>>, prune: bool, reuse: Reuse) -> Self {
        let root_font = match root {
            LayoutInputNode::Element { style, .. } =>
                [style.inherited.font_size.to_bits(), style.inherited.root_font_size.to_bits()],
            _ => [0; 2],
        };
        let prev = prev.filter(|p| p.tree.nodes.len() == p.cache.local.len()
            && (reuse == Reuse::Blocks || Self::same_viewport(p.cache.outer_viewport, viewport)));
        let mut frame = Self { prev, plan: Plan::default(),
            next: LayoutFragCache { outer_viewport: viewport, ..Default::default() },
            font_map: vec![None; prev.map_or(0, |p| p.tree.font_table.len())], retry: false, excluded: 0, reuse,
            copied: 0, reused_subtrees: 0, root_font };
        let mut found = 0;
        // The body's writing mode can override the computed root mode.
        let horizontal = !crate::propagating_body_style(root).is_some_and(|(_, s)| s.inherited.writing_mode().is_vertical());
        frame.visit(root, horizontal, &mut found);
        if let Some(p) = prev.filter(|p| p.dirty_nodes.len() == found) {
            // A resize changes the root constraint. Build complete boxes so
            // each miss can lay out immediately, without restarting the page.
            let prune = prune && Self::same_viewport(p.cache.outer_viewport, viewport)
                && Self::same_viewport(p.tree.viewport, viewport);
            for (id, candidate) in &mut frame.plan {
                if let Some(old) = p.cache.entries.get(id).filter(|e| candidate.clean && e.key.root_font == root_font) {
                    candidate.skip = prune && !candidate.whole;
                    candidate.orders = old.orders;
                }
            }
        } else {
            frame.prev = None;
        }
        frame
    }

    // Only prune through ordinary block flow and the items of a row flex
    // container that sizes them without their contents. A grid or a column
    // can probe its items before layout, a clamp or trim can rewrite
    // their lines afterwards, and a preceding float can force intrinsic sizing
    // or narrow the lines of a block that shares its formatting context. The
    // engine never reads a query container's size for its descendants: the
    // caller restyles them when a query moves, marking them dirty.
    fn visit<'n>(&mut self, node: &'n LayoutInputNode, path: bool, found: &mut usize) {
        struct Visit<'a> {
            node: &'a LayoutInputNode,
            children: &'a [LayoutInputNode],
            present: [bool; 2],
            dirty: bool,
            safe: bool,
            affects_next: bool,
            descend: bool,
            candidate: bool,
            /// The children are the items of a flex container on the path.
            items: bool,
            item: bool,
            /// The box is a flex item on the path, or inside one.
            in_item: bool,
            probed: bool,
            whole: bool,
        }

        let blocks = self.reuse == Reuse::Blocks;
        let mut enter = |node: &'n LayoutInputNode, path: bool, item: bool, in_item: bool, item_child: bool, probed: bool, root: bool| {
            let id = node.id();
            let dirty = self.prev.is_some_and(|p| p.dirty_nodes.contains(&id));
            *found += usize::from(dirty);
            let LayoutInputNode::Element { style, tag, children, marker, .. } = node else {
                return Visit { node, children: &[], present: [false; 2], dirty, safe: true, affects_next: false,
                    descend: false, candidate: false, items: false, item, in_item, probed, whole: false };
            };
            let bs = &style.box_style;
            let measures_item = item && !probed && !sized_flex_item(bs);
            let path = path && (blocks || !measures_item);
            let in_item = in_item || item;
            let affects_next = bs.float != Float::None || crate::run_in::is_run_in_style(style);
            // The builder registers 3D context children and initial scroll
            // targets as it visits them. A cached ancestor cannot omit them.
            let safe = !affects_next && !bs.has_perspective() && !bs.transform_style_preserve_3d()
                && !style.inherited.writing_mode().is_vertical() && !bs.fx.anchored_container
                && marker.is_none() && !tag.eq_ignore_ascii_case("fieldset")
                && bs.first_letter.is_none() && bs.misc.line_clamp.is_none() && bs.misc.std_line_clamp.is_none()
                && bs.misc.counter_reset.is_empty() && bs.misc.counter_set.is_empty() && bs.misc.counter_increment.is_empty()
                && !matches!(&bs.misc.content, Content::Items(items) if items.iter().any(|i| !matches!(i, ContentItem::Text(_))))
                && matches!(style.inherited.quotes, Quotes::Auto)
                && matches!(bs.display, Display::Block | Display::FlowRoot | Display::Inline | Display::InlineBlock
                    | Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid | Display::None)
                && bs.ext.as_deref().is_none_or(|e| {
                    e.anchor.is_none() && e.marker_picture.is_none() && e.first_line.is_none()
                        // Indefinite column sizing can use the post-gutter viewport
                        // height as the available space for calc-size(stretch, ...).
                        && !e.extra_props.iter().any(|(id, v)| matches!(id,
                            PropId::Height | PropId::MinHeight | PropId::MaxHeight | PropId::FlexBasis)
                            && (blocks || v.starts_with("calc-size(")))
                        && [PropId::AnchorName, PropId::AnchorScope, PropId::PositionAnchor, PropId::PositionArea,
                            PropId::PositionVisibility, PropId::PositionTryFallbacks,
                            PropId::ColumnWidth, PropId::ColumnCount, PropId::ColumnHeight, PropId::TextBoxTrim,
                            PropId::ContentVisibility, PropId::MarginTrim, PropId::ScrollInitialTarget].iter().all(|&p| e.extra(p).is_none())
                        && [PropId::GridTemplateColumns, PropId::GridTemplateRows].iter()
                            .all(|&p| !e.extra(p).is_some_and(|v| v.starts_with("subgrid")))
                });
            let block = matches!(bs.display, Display::Block | Display::FlowRoot);
            let flex = path && safe && flex_children(style, children);
            // Intrinsic row widths and column heights read an item's
            // contents before placement. Keep its boxes for those probes.
            let probed = probed || measures_item || style.is_out_of_flow() || (flex && !bs.flex_direction.is_row());
            let descend = path && safe && (block || flex)
                && !bs.width.is_intrinsic() && !bs.limits.min_width.is_intrinsic() && !bs.limits.max_width.is_intrinsic()
                && bs.limits.aspect_ratio.effective(None).is_none() && bs.paint.text_decoration_line.is_none()
                && bs.grid.justify_self == makepad_web_css::JustifySelf::Auto
                && bs.grid.justify_items == makepad_web_css::JustifyItems::Normal
                && bs.ext.as_deref().is_none_or(|e| [PropId::Width, PropId::MinWidth, PropId::MaxWidth,
                    PropId::JustifySelf, PropId::JustifyItems].iter().all(|&p| e.extra(p).is_none()));
            let candidate = path && (!item || probed) && (root || blocks || probed || bfc::style_establishes_bfc(style))
                && (block || matches!(bs.display, Display::Flex | Display::Grid))
                && !tag.eq_ignore_ascii_case("body");
            // A child of a stretched item lays out at an indefinite and then a definite
            // containing block height, so a pruned one would always retry.
            // Keep the positioned boundary and its ancestors live. Children can
            // match their final constraints but must be built in full:
            // out-of-flow layout runs after the in-flow pass can ask for a retry.
            // Each conditional inner gutter must participate in the overflow
            // check. Keep its box and ancestors live, but reuse what it contains.
            let conditional = (bs.overflow_x == Overflow::Auto || bs.overflow_y == Overflow::Auto)
                && bs.scrollbar_thickness(&style.inherited) != 0.;
            // A transform changes the overflow of its own box, not the
            // constraints inside it. Recompute the transform around any hits.
            let isolated = safe && !bs.has_transform() && !style.is_out_of_flow() && bs.position != Position::Sticky && !conditional;
            Visit { node, children, present: [false; 2], dirty, safe: isolated, affects_next, descend, candidate,
                items: descend && flex, item, in_item, probed, whole: probed || in_item && (block || item_child) }
        };
        let mut stack = vec![enter(node, path, false, false, false, false, true)];
        while let Some(parent) = stack.last_mut() {
            if let Some((child, rest)) = parent.children.split_first() {
                parent.children = rest;
                let frame = enter(child, parent.descend, parent.items, parent.in_item, parent.item, parent.probed, false);
                stack.push(frame);
                continue;
            }
            let Visit { node: child, mut dirty, present, safe: isolated, affects_next: affects, candidate, whole, item, .. } =
                stack.pop().unwrap();
            let previous = self.prev.and_then(|p| p.cache.pseudos.get(&child.id()));
            dirty |= previous.is_some_and(|pair| pair.iter().zip(present).any(|(old, seen)| old.is_some() && !seen));
            if candidate && isolated {
                self.plan.insert(child.id(), Candidate { clean: !dirty, whole, flex_item: item, ..Default::default() });
            }
            let Some(parent) = stack.last_mut() else { break };
            let id = parent.node.id();
            let mut changed = dirty;
            // Count all caller-supplied dirty IDs, including generated text.
            // Only cancel their propagation for an identical generated box.
            if let LayoutInputNode::Element { tag, children, .. } = child {
                if isolated && matches!(tag.as_str(), "::before" | "::after")
                    && matches!(children.as_slice(), [] | [LayoutInputNode::Text { .. }])
                {
                    let slot = usize::from(tag == "::after");
                    parent.present[slot] = true;
                    let same = self.prev.and_then(|p| p.cache.pseudos.get(&id)).and_then(|pair| pair[slot].as_ref()).filter(|old| old.as_ref() == child);
                    changed = same.is_none();
                    if let Some(candidate) = self.plan.get_mut(&child.id()) { candidate.clean = !changed; }
                    self.next.pseudos.entry(id).or_default()[slot] = Some(same.cloned().unwrap_or_else(|| Arc::new(child.clone())));
                }
            }
            parent.dirty |= changed;
            parent.safe &= isolated;
            if affects {
                // A float can narrow later lines in the same formatting
                // context. It cannot reach past the box that contains it.
                // Keep that box's own float or run-in dependency intact.
                parent.descend = false;
                if let LayoutInputNode::Element { tag, style, .. } = parent.node {
                    let contains = matches!(style.box_style.display, Display::Block | Display::FlowRoot | Display::InlineBlock
                        | Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
                        && !tag.eq_ignore_ascii_case("body")
                        && (parent.item || style.is_out_of_flow() || bfc::style_establishes_bfc(style));
                    parent.affects_next |= !contains;
                }
            }
        }
    }
}

/// Exclude collapsed items, which flex every item twice (Flexbox §4.4),
/// and legacy `-webkit-box`, whose clamp rewrites lines.
fn flex_children(style: &ComputedStyle, children: &[LayoutInputNode]) -> bool {
    let bs = &style.box_style;
    let collapsed = |s: &ComputedStyle| s.inherited.visibility == Visibility::Collapse;
    bs.display == Display::Flex && !bs.misc.legacy_box && !collapsed(style)
        && !children.iter().any(|c| matches!(c, LayoutInputNode::Element { style, .. } if collapsed(style)))
}

/// Whether a horizontal row flex container sizes this item on its main axis
/// without reading the item's contents: a definite flex basis, and no automatic
/// minimum size taken from its min-content width (Flexbox §4.5, §9.2). Its
/// container then reads it only by laying it out.
fn sized_flex_item(bs: &BoxStyle) -> bool {
    use LengthOrAuto as L;
    let basis = if matches!(bs.limits.flex_basis, L::Auto) { &bs.width } else { &bs.limits.flex_basis };
    let scrolls = matches!(bs.overflow_x, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
    matches!(basis, L::Length(_))
        && match bs.limits.min_width { L::Length(_) => true, L::Auto => scrolls, _ => false }
        && matches!(bs.limits.max_width, L::Length(_) | L::Auto)
        && bs.limits.aspect_ratio.effective(None).is_none()
        && bs.ext.as_deref().is_none_or(|e| [PropId::Width, PropId::MinWidth, PropId::MaxWidth, PropId::FlexBasis]
            .iter().all(|&p| e.extra(p).is_none()))
}

/// A miss can span any number of child layouts on the block flow stack.
pub(crate) enum Lookup<'a> {
    Ready(Frag<'a>),
    Layout(Option<Record>),
}

pub(crate) struct Record {
    id: LayoutNodeId,
    key: FragCacheKey,
    start: usize,
    orders: u32,
}

/// A block sharing the parent's formatting context can be reused only
/// when no float or exclusion narrows it.
pub(crate) fn lookup<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, e: BoxEdges, pass: Pass,
    unobstructed: bool) -> Lookup<'a> {
    let Some((id, candidate, frame)) = ctx.frame.as_deref().and_then(|frame| {
        let id = b.id?;
        Some((id, frame.plan.get(&id)?, frame))
    }) else { return Lookup::Layout(None) };
    let independent = c.independent || bfc::independent_box(b);
    if !(independent || unobstructed && matches!(b.kind, BoxKind::Block)) || !measure_cache::cacheable(b)
        || !matches!(b.kind, BoxKind::Block | BoxKind::Flex | BoxKind::Grid)
        || (pass.measure_only && !independent) || pass.keep_edges || ctx.clamp.defer_balance || ctx.clamp.split_spaces
    {
        if candidate.skip { ctx.frame.as_mut().unwrap().retry = true; }
        return Lookup::Layout(None);
    }
    // A probe reads only the measurement (`Pass::measure_only`), which the last
    // placed layout at the same constraint holds with its baselines, as the
    // measure cache answers within a pass: key it as that layout.
    let probe = pass.measure_only;
    let pass = Pass { measure_only: false, needs_baselines: false, ..pass };
    let edges = |v: EdgeSizes| [v.top, v.right, v.bottom, v.left].map(f32::to_bits);
    let key = FragCacheKey {
        // The plan excludes orthogonal content, tables, exclusions,
        // positioned descendants and viewport-based column sizing. For
        // these boxes a resize reaches layout through the constraints and
        // edges. Keep the full viewport key for independent-only callers.
        measurement: MeasureKey::at_viewport(ctx, c, measure_cache::Entry::Bfc, None, pass,
            if frame.reuse == Reuse::Blocks { Size::ZERO } else { frame.next.outer_viewport }),
        direction: b.style.inherited.direction, writing_mode: b.style.inherited.writing_mode(),
        root_font: frame.root_font,
        stretch_adjoin: b.stretch_adjoin.get(), flex_item: candidate.flex_item,
        edges: [edges(e.margin), edges(e.border), edges(e.padding)], auto: e.auto, independent,
    };
    let start = ctx.fonts.trace.len();
    let orders = candidate.orders;
    let laid = candidate.laid.clone();
    if let Some(prev) = frame.prev.filter(|_| candidate.clean) {
        // A probe may intern fonts before the next sibling. The later
        // placement can read additional fonts, so only use its measurement
        // for a probe when there is no font order to reproduce.
        if let Some(old) = prev.cache.entries.get(&id).filter(|old| old.key == key && (!probe || old.fonts.is_empty())) {
            let mut frag = old.measurement.frag(b);
            frag.border = e.border;
            b.gutters.inset(&b.style, &mut frag.border);
            frag.padding = e.padding;
            frag.mt = old.mt;
            frag.mb = old.mb;
            frag.mb_has_clearance = old.clearance;
            frag.collapse_through = old.through;
            frag.flow_height = old.flow_height;
            // Nothing of a probe is placed: no subtree to copy, no fonts to replay.
            if probe { return Lookup::Ready(frag); }
            let frame = ctx.frame.as_mut().unwrap();
            for &font in &prev.cache.fonts[old.fonts.clone()] {
                let slot = &mut frame.font_map[font as usize];
                if let Some(mapped) = *slot {
                    ctx.fonts.trace.push(mapped);
                } else {
                    *slot = Some(ctx.fonts.intern(&prev.tree.font_table[font as usize]));
                }
            }
            let mut entry = old.clone();
            entry.fonts = start..ctx.fonts.trace.len();
            frag.cache = Some(Box::new(entry));
            return Lookup::Ready(frag);
        }
    }
    if probe {
        if candidate.skip { ctx.frame.as_mut().unwrap().retry = true; }
        return Lookup::Layout(None);
    }
    if candidate.skip {
        // The builder omitted this box's children. Retry with full boxes once
        // the actual parent constraint disproves the predicted hit.
        ctx.frame.as_mut().unwrap().retry = true;
        return Lookup::Ready(Frag::new(b));
    }
    // A box laid out again in this pass (a stretched flex item's child) reads the inline
    // segments its first layout built and interns none of their fonts: lead with that
    // layout's fonts, so a replay interns them where a fresh layout first does.
    if let Some(first) = laid { ctx.fonts.trace.extend_from_within(first); }
    Lookup::Layout(Some(Record { id, key, start, orders }))
}

impl Record {
    pub(crate) fn store(self, ctx: &mut Ctx, frag: &mut Frag<'_>) {
        let fonts = self.start..ctx.fonts.trace.len();
        if let Some(candidate) = ctx.frame.as_deref_mut().and_then(|frame| frame.plan.get_mut(&self.id)) {
            candidate.laid.get_or_insert_with(|| fonts.clone());
        }
        frag.cache = Some(Box::new(Entry {
            key: self.key, measurement: MeasureVal::of(frag), mt: frag.mt, mb: frag.mb, clearance: frag.mb_has_clearance,
            through: frag.collapse_through, flow_height: frag.flow_height, reused: false, nodes: 0..0, fonts, orders: self.orders,
        }));
    }
}

impl Frame<'_> {
    pub fn record(&mut self, f: &Frag<'_>) {
        use crate::paintable::FragItem;
        let offsets = &mut self.next.offsets;
        let start = offsets.len();
        // These paths either introduce external links or merge text fragments
        // using document-space distances. Reject the entire enclosing range.
        if f.fragment_count > 1 || f.style.has_transform() || f.style.is_out_of_flow()
            || f.marker.is_some() || f.marker_image.is_some() || f.anchor_scroll.is_some()
            || f.is_fieldset || !f.column_boxes.is_empty() || !f.column_rules.is_empty()
            || !f.collapsed_edges.is_empty() || f.stacking_parent_order.is_some()
        {
            self.excluded += 1;
        }
        for line in &f.lines {
            if line.shaping.is_some() || line.projection.is_some() { self.excluded += 1; }
            offsets.push(Point::new(line.rect.x, line.rect.y));
            for item in &line.items {
                let r = match item {
                    FragItem::Text(t) => t.rect,
                    FragItem::InlineBox { rect, .. } => *rect,
                    FragItem::Atomic { .. } => continue,
                };
                offsets.push(Point::new(r.x, r.y));
            }
        }
        self.next.local.push(Local {
            pos: f.pos, border: Point::new(f.border.left, f.border.top), padding: f.padding,
            flow: ChildFlow::of(f), height: f.flow_height, tail: f.flow_tail, offset: start,
        });
    }
}

struct Extent {
    node: usize,
    border: f32,
    padding: f32,
    content: f32,
    flow: f32,
    tail: f32,
}

/// The tallest item of a single-line row determines its auto cross size.
/// The other items neither stretch nor move and the changed item's contents
/// are not an input to its main size.
fn grows_with_item(tree: &PaintableTree, p: usize, item: usize, height: f32) -> bool {
    let n = &tree.nodes[p];
    let b = &n.style.box_style;
    let h = n.content_box.height;
    if !b.flex_direction.is_row() || b.flex_wrap != FlexWrap::NoWrap || b.misc.legacy_box
        || !sized_flex_item(&tree.nodes[item].style.box_style) || !n.column_rules().is_empty()
    { return false; }
    n.children.iter().all(|&c| {
        let child = &tree.nodes[c];
        let bs = &child.style.box_style;
        let align = bs.align_self.resolve(b.align_items);
        let margin = &bs.margin;
        !child.style.is_out_of_flow() && !bs.height.has_percent()
            && !bs.limits.min_height.has_percent() && !bs.limits.max_height.has_percent()
            && !bs.pos.inset.top.has_percent() && !bs.pos.inset.bottom.has_percent()
            && margin.top.resolve(n.content_box.width) == Some(0.) && margin.bottom.resolve(n.content_box.width) == Some(0.)
            && if c == item {
                matches!(align, AlignItems::Normal | AlignItems::Stretch | AlignItems::FlexStart)
                    && child.border_box.height == h
            } else {
                align == AlignItems::FlexStart && child.border_box.height < h.min(height)
            }
    })
}

/// Propagate the new height through auto-sized parents, replaying the
/// placement of any following blocks whose own constraints stay fixed.
fn growth_path(cache: &LayoutFragCache, tree: &PaintableTree, list: usize, last: (f32, f32, f32),
    moved: &mut Vec<(usize, f32)>) -> Option<Vec<Extent>> {
    let mut path = Vec::new();
    let mut child: Option<(usize, f32)> = None;
    for i in std::iter::successors(Some(list), |&i| tree.nodes[i].parent) {
        let n = &tree.nodes[i];
        let b = &n.style.box_style;
        if n.id.is_none() || n.content != PaintContent::Box || n.fragment_count > 1 || !n.lines.is_empty()
            || n.is_ib_wrapper() || b.position != Position::Static || b.float != Float::None || b.clear != Clear::None
            || n.style.inherited.writing_mode().is_vertical() || n.style.inherited.direction != Direction::Ltr
            || b.clips_overflow() || b.establishes_abs_cb() || b.has_block_step() || b.fx.container_type == ContainerType::Size
            || b.first_letter.is_some() || b.misc.line_clamp.is_some() || b.misc.std_line_clamp.is_some()
            || !b.height.is_auto() || !b.limits.min_height.is_auto() || !b.limits.max_height.is_auto()
            || b.limits.aspect_ratio.effective(None).is_some() || b.width.is_intrinsic()
            || b.limits.min_width.is_intrinsic() || b.limits.max_width.is_intrinsic()
            || b.ext.as_ref().is_some_and(|e| e.first_line.is_some() || [PropId::Contain, PropId::ContentVisibility,
                PropId::MarginTrim, PropId::TextBoxTrim, PropId::ColumnWidth, PropId::ColumnCount,
                PropId::Height, PropId::MinHeight, PropId::MaxHeight, PropId::AnchorName, PropId::AnchorScope]
                .iter().any(|&p| e.extra(p).is_some()))
            || tree.floats_in_bfc(tree.bfc_root_of(i)).len() != 0
            || crate::align_util::has_block_align_content(b)
        { return None; }
        let local = &cache.local[i];
        let width = n.parent.map_or(tree.viewport.width, |p| tree.nodes[p].content_box.width);
        let edges = bfc::box_edges(&n.style, width);
        let bh = edges.border.vertical();
        let pb = edges.pb_height();
        if edges.padding != local.padding || local.height + pb != n.border_box.height
            || n.border_box.height - bh != n.padding_box.height
        { return None; }
        let keep_margin = tree.bfc_root_of(i) == i || edges.border.bottom > 0. || edges.padding.bottom > 0.;
        let end = |y: f32, h: f32, mb: f32| (y + h + if keep_margin { mb } else { 0. }).max(0.);
        let (tail, flow) = match (b.display, child) {
            (Display::Block | Display::FlowRoot, None) => {
                let (y, height, bottom) = last;
                let old = *n.children.last()?;
                if end(local.tail, tree.nodes[old].border_box.height, cache.local[old].flow.end) != local.height {
                    return None;
                }
                (y, end(y, height, bottom))
            }
            (Display::Block | Display::FlowRoot, Some((c, h))) => {
                if n.children.iter().any(|&k| {
                    let s = &tree.nodes[k].style;
                    let bs = &s.box_style;
                    // Out-of-flow children at the root use the viewport,
                    // except that auto insets can read a static position.
                    s.is_out_of_flow() && (i != 0 || bs.pos.inset.top.is_auto() && bs.pos.inset.bottom.is_auto())
                        || bs.height.has_percent() || bs.limits.min_height.has_percent()
                        || bs.limits.max_height.has_percent() || bs.pos.inset.top.has_percent() || bs.pos.inset.bottom.has_percent()
                }) { return None; }
                let mut prev = c;
                let mut height = h;
                let mut tail = local.tail;
                let mut old = tail;
                for &k in n.children.iter().skip_while(|&&k| k != c).skip(1).filter(|&&k| !tree.nodes[k].style.is_out_of_flow()) {
                    if prev == c {
                        // The content offset has already rounded into pos.
                        // Start at the exact pre-offset flow coordinate.
                        if local.border.y != 0. || local.padding.top != 0. { return None; }
                        old = cache.local[c].pos.y;
                        tail = old;
                    }
                    let e = cache.entries.get(&tree.nodes[k].id?)?;
                    if e.nodes.start != k || e.through || e.clearance || cache.local[k].flow.shift.y != 0.
                        || tree.nodes[k].style.box_style.clear != Clear::None
                    { return None; }
                    let pending = tree.nodes[prev].rare.as_ref().and_then(|r| r.adjoining)
                        .map_or_else(|| Collapse::of(cache.local[prev].flow.end), |(_, mb)| mb);
                    let gap = pending.join(e.mt).value();
                    old = old + tree.nodes[prev].border_box.height + gap;
                    if old != cache.local[k].pos.y { return None; }
                    tail = tail + height + gap;
                    if old != tail { moved.push((k, tail)); }
                    height = tree.nodes[k].border_box.height;
                    prev = k;
                }
                let mb = cache.local[prev].flow.end;
                if old != local.tail || end(old, tree.nodes[prev].border_box.height, mb) != local.height { return None; }
                (tail, end(tail, height, mb))
            }
            (Display::Flex, Some((c, h))) if grows_with_item(tree, i, c, h) => (local.tail, h),
            _ => return None,
        };
        let border = flow + pb;
        let padding = (border - bh).max(0.);
        let content = (padding - local.padding.vertical()).max(0.);
        if !border.is_finite() || content == 0. { return None; }
        path.push(Extent { node: i, border, padding, content, flow, tail });
        child = Some((i, border));
    }
    let root = tree.root()?;
    if scroll_overflow_neg(&root.style) != (false, false)
        || root.style.box_style.scrollbar_thickness(&root.style.inherited) != 0.
        || tree.out_of_flow_nodes.iter().any(|&i| tree.nodes[i].anchor_scroll().is_some())
    { return None; }
    Some(path)
}

/// First and last margins have to collapse with the same external margins
/// before and after the edit. Internally the gap is the adjoining pair.
struct BlockRun {
    top: f32,
    bottom: f32,
    constraint: MeasureKey,
}

impl BlockRun {
    fn entry<'a>(&self, cache: &'a LayoutFragCache, t: &PaintableTree, i: usize) -> Option<&'a Entry> {
        let n = &t.nodes[i];
        let e = cache.entries.get(&n.id?)?;
        let b = &n.style.box_style;
        if e.nodes.start != i || e.key.measurement != self.constraint || e.through || e.clearance
            || e.mt != Collapse::of(self.top) || e.mb != Collapse::of(self.bottom)
            || b.position != Position::Static || b.clear != Clear::None
            || !matches!(b.display, Display::Block | Display::FlowRoot | Display::Flex | Display::Grid)
            || n.border_box.height <= 0. || b.is_query_container()
        { return None; }
        Some(e)
    }
}

impl LayoutFragCache {
    /// Replace a contiguous run in a plain block flow. The caller has proved
    /// the retained children's inputs unchanged. New children come from the
    /// same width, writing mode and font environment under a single block.
    /// On failure both trees are untouched. Removed slots are reclaimed only
    /// if they are the tail of the arena, otherwise normal layout compacts it.
    pub fn splice_blocks(&mut self, tree: &mut PaintableTree, parent: usize, remove: Range<usize>,
        added: Option<(PaintableTree, Self)>) -> Option<usize> {
        self.edit_blocks(tree, parent, remove, added, None)
    }

    /// Move the existing rows in a block flow. A reinserted row can have
    /// been edited while detached. Check those rows against their current
    /// layout, including the text, styles and local offsets, before reuse.
    pub fn reorder_blocks(&mut self, tree: &mut PaintableTree, parent: usize, order: Vec<usize>,
        checked: Option<(PaintableTree, Self)>) -> Option<usize> {
        let list = tree.nodes.get(parent)?;
        let mut seen = HashSet::with_capacity(order.len());
        if order.len() != list.children.len() || !order.iter().all(|&s| seen.insert(s))
            || !list.children.iter().all(|s| seen.contains(s))
        { return None; }
        if let Some((mut t, mut cache)) = checked {
            if self.local.len() != tree.nodes.len() || cache.local.len() != t.nodes.len()
                || t.viewport != tree.viewport || t.root()?.content_box.width != list.content_box.width
                || !t.out_of_flow_nodes.is_empty() || !cache.pseudos.is_empty()
            { return None; }
            let mut fonts = Vec::new();
            for f in &t.font_table {
                fonts.push(tree.font_table.iter().position(|old| old == f)? as u32);
            }
            for i in t.root()?.children.to_vec() {
                let id = t.nodes[i].id?;
                let a = self.entries.get(&id)?;
                let b = cache.entries.get(&id)?;
                if !seen.contains(&a.nodes.start) || b.nodes.start != i || a.nodes.len() != b.nodes.len()
                    || a.orders != b.orders || a.key.measurement != b.key.measurement
                    || a.mt != b.mt || a.mb != b.mb
                { return None; }
                let fresh = b.nodes.clone();
                self.check_row(tree, a.nodes.clone(), &mut t, &mut cache, fresh, &fonts)?;
            }
        }
        self.edit_blocks(tree, parent, 0..0, None, Some(order))
    }

    fn edit_blocks(&mut self, tree: &mut PaintableTree, parent: usize, remove: Range<usize>,
        added: Option<(PaintableTree, Self)>, reorder: Option<Vec<usize>>) -> Option<usize> {
        let list = tree.nodes.get(parent)?;
        let children = &list.children;
        if self.local.len() != tree.nodes.len() || remove.end > children.len() || remove.start > remove.end
            || remove.len() == children.len() || remove.is_empty() != (added.is_some() || reorder.is_some())
        { return None; }
        let first = *children.first()?;
        let first_entry = self.entries.get(&tree.nodes[first].id?)?;
        let run = BlockRun { top: first_entry.mt.value(), bottom: first_entry.mb.value(), constraint: first_entry.key.measurement };
        if run.top < 0. || run.bottom < 0. { return None; }
        let margin = run.top.max(run.bottom);
        let origin = self.local[parent].border.y + self.local[parent].padding.top;
        let left = self.local[parent].border.x + self.local[parent].padding.left;
        let mut y = if tree.bfc_root_of(parent) == parent || origin > 0. { run.top } else { 0. };
        let mut cursor = y;
        let mut last = None;
        let mut order = tree.nodes[first].tree_order;
        let mut retired = tree.nodes.len();
        let mut orders = 0u32;
        for (k, &i) in children.iter().enumerate() {
            if self.local[i].pos.y != y + origin || tree.nodes[i].tree_order != order { return None; }
            let e = run.entry(self, tree, i)?;
            let h = tree.nodes[i].border_box.height;
            let span = e.orders.checked_add(1)?;
            if remove.contains(&k) {
                if tree.nodes[e.nodes.clone()].iter().any(|n| n.content == PaintContent::Frame
                    || n.id.is_some_and(|id| self.pseudos.contains_key(&id) || tree.subframes.contains_key(&id)
                        || tree.embedded_surfaces.contains_key(&id)))
                { return None; }
                if k == remove.start { retired = e.nodes.start; }
                if e.nodes.start != retired { return None; }
                retired = e.nodes.end;
                orders = orders.checked_add(span)?;
            }
            order = order.checked_add(span)?;
            if k < remove.start { last = Some((y, h, run.bottom)); }
            y = y + h + margin;
            if k < remove.start { cursor = y; }
        }
        if retired != tree.nodes.len() { return None; }
        let order = children.get(remove.start).map_or(order, |&i| tree.nodes[i].tree_order);
        let mut fonts = Vec::new();
        let mut inserted = Vec::new();
        let mut moved = Vec::new();
        let mut place = |i, height| {
            moved.push((i, cursor + origin));
            last = Some((cursor, height, run.bottom));
            cursor = cursor + height + margin;
        };
        if let Some((t, cache)) = &added {
            if t.viewport != tree.viewport || t.root()?.content_box.width != list.content_box.width
                || cache.local.len() != t.nodes.len() || !t.out_of_flow_nodes.is_empty() || t.root()?.children.is_empty()
                || !cache.pseudos.is_empty() || !t.embedded_surfaces.is_empty() || !t.subframes.is_empty()
            { return None; }
            for f in &t.font_table {
                fonts.push(tree.font_table.iter().position(|old| old == f)? as u32);
            }
            let first_order = t.nodes[1].tree_order;
            for &i in &t.root()?.children {
                let e = run.entry(cache, t, i)?;
                if t.nodes[i].tree_order != first_order.checked_add(orders)? { return None; }
                orders = orders.checked_add(e.orders.checked_add(1)?)?;
                let slot = tree.nodes.len() + (i - 1);
                inserted.push(slot);
                place(slot, t.nodes[i].border_box.height);
            }
            let new_range = first_order..first_order.checked_add(orders)?;
            if t.nodes.iter().skip(1).any(|n| n.id.is_some_and(|id| tree.index_of(id).is_some())
                || !new_range.contains(&n.tree_order) || n.style.box_style.is_query_container()
                || n.content == PaintContent::Frame || n.stacking_parent().is_some())
            { return None; }
        }
        // Re-run the same additions as normal block flow. A translation by
        // the height delta would drift once a long column rounds its sums.
        let mut moved_orders = Vec::new();
        let mut next = order;
        for &i in reorder.as_deref().unwrap_or(&children[remove.end..]) {
            if reorder.is_some() {
                let e = self.entries.get(&tree.nodes[i].id?)?;
                if tree.nodes[i].tree_order != next { moved_orders.push((e.nodes.clone(), next)); }
                next = next.checked_add(e.orders.checked_add(1)?)?;
            }
            place(i, tree.nodes[i].border_box.height);
        }
        let path = growth_path(self, tree, parent, last?, &mut moved)?;
        let shift_from = if added.is_some() { order } else { order.checked_add(orders)? };
        let count = children.len() - remove.len();
        let mut children = reorder.unwrap_or_else(|| children.to_vec());
        let cut = children.get(remove.start).copied();
        children.splice(remove.clone(), inserted.iter().copied());
        // No fallible work follows. Reuse the unchanged slots, including the
        // text owners and fonts in every moved subtree.
        for extent in &path {
            if let Some(id) = tree.nodes[extent.node].id { self.entries.remove(&id); }
        }
        if !remove.is_empty() {
            let at = cut.unwrap();
            for i in at..tree.nodes.len() {
                if let Some(id) = tree.nodes[i].id {
                    tree.remove_index_if(id, i);
                    self.entries.remove(&id);
                }
            }
            self.offsets.truncate(self.local[at].offset);
            self.local.truncate(at);
            self.fonts.truncate(self.entries.values().map(|e| e.fonts.end).max().unwrap_or(0));
            tree.nodes.truncate(at);
        }
        // The builder assigned a contiguous order span to each cached
        // subtree. Skip that entire arena range when it precedes the edit,
        // even after earlier splices have separated arena and DOM order.
        let mut i = 0;
        while orders != 0 && i < tree.nodes.len() {
            let n = &mut tree.nodes[i];
            if n.tree_order >= shift_from {
                if added.is_some() { n.tree_order += orders; } else { n.tree_order -= orders; }
            } else if let Some(e) = n.id.and_then(|id| self.entries.get(&id)) {
                if e.nodes.start == i && e.orders < shift_from - n.tree_order {
                    i = e.nodes.end;
                    continue;
                }
            }
            i += 1;
        }
        for (range, new) in moved_orders {
            let old = tree.nodes[range.start].tree_order;
            for n in &mut tree.nodes[range] { n.tree_order = new + (n.tree_order - old); }
        }
        if let Some((t, cache)) = added {
            self.append_blocks(tree, parent, order, t, cache, &fonts);
        }
        tree.nodes[parent].children = children.into();
        for i in inserted { self.local[i].pos.x += left; }
        for (i, y) in moved {
            if i < retired && self.local[i].pos.y == y { continue; }
            self.local[i].pos.y = y;
            self.relocate(tree, i);
        }
        for extent in path {
            let i = extent.node;
            let n = &mut tree.nodes[i];
            n.border_box.height = extent.border;
            n.padding_box.height = extent.padding;
            n.content_box.height = extent.content;
            self.local[i].height = extent.flow;
            self.local[i].tail = extent.tail;
            self.refold(tree, i);
        }
        tree.refresh_content_size(self.local[0].flow.margin);
        Some(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bfc::{box_edges, WidthMode};
    use makepad_web_css::LengthPercentage;
    use makepad_web_types::FixedTextMeasurer;

    /// A probe of a clean candidate at the constraint of its last placed layout is
    /// answered from that layout when it read no fonts: no box laid out, no subtree
    /// attached to copy, no font replayed. A layout that read fonts, or another
    /// constraint, is laid out again, and a pruned one asks for the frame again with
    /// its children rather than give an empty measurement.
    #[test]
    fn probes_read_the_last_placed_measurement() {
        for with_text in [false, true] {
            let mut outer = ComputedStyle::default();
            outer.box_style.display = Display::FlowRoot;
            outer.box_style.padding.top = LengthPercentage::Px(3.5);
            let mut para = ComputedStyle::default();
            para.box_style.display = Display::Block;
            para.box_style.padding.top = LengthPercentage::Px(12.0);
            let text = with_text.then(|| LayoutInputNode::text(3, "words that wrap over a few lines of the box"));
            let root = LayoutInputNode::element(1, "div", outer, vec![LayoutInputNode::element(2, "p", para, text.into_iter().collect())]);
            let viewport = Size::new(200.0, 100.0);
            let (tree, cache) = crate::compute_layout_with_cache(&root, viewport, &mut FixedTextMeasurer, None);
            let placed = tree.nodes[0].border_box;
            let dirty = HashSet::new();
            let prev = PrevLayout { tree: &tree, cache: &cache, dirty_nodes: &dirty };
            for (cb_width, prune, baselines) in [(200.0, true, false), (200.0, false, true), (180.0, true, false), (180.0, false, true)] {
                let mut frame = Frame::new(&root, viewport, Some(prev), prune, Reuse::Independent);
                let (b, named_scopes, ..) = crate::box_tree::build_planned(&root, Some(&mut frame.plan), None,
                    &mut Default::default(), None).unwrap();
                assert_eq!(b.children.is_empty(), prune, "a clean candidate's children are omitted only when pruned");
                let mut measurer = FixedTextMeasurer;
                let mut ctx = Ctx { measurer: &mut measurer, viewport, named_scopes, clamp: Default::default(),
                    orthogonal_limit: None, fonts: Default::default(), frame: Some(Box::new(frame)), counter: Default::default() };
                ctx.fonts.record = true;
                let c = Constraint { cb_width, cb_height: Some(viewport.height), width: WidthMode::Stretch, forced_height: None, independent: true };
                let probe = Pass { measure_only: true, needs_baselines: baselines, ..Pass::default() };
                let answer = lookup(&mut ctx, &b, &c, box_edges(&b.style, cb_width), probe, false);
                let retry = ctx.frame.as_ref().unwrap().retry;
                let what = format!("text {with_text}, cb_width {cb_width}, pruned {prune}");
                match answer {
                    Lookup::Ready(frag) => {
                        assert!(cb_width == 200.0 && !with_text, "{what}: answered at another constraint or over fonts to replay");
                        assert!(frag.cache.is_none() && frag.children.is_empty(), "{what}: a probe carries nothing to place");
                        assert_eq!((frag.size.width, frag.size.height), (placed.width, placed.height), "{what}");
                        assert!(ctx.fonts.trace.is_empty() && !retry, "{what}");
                    }
                    Lookup::Layout(record) => {
                        assert!(cb_width == 180.0 || with_text, "{what}: the placed constraint missed");
                        assert!(record.is_none(), "{what}: a probe records no entry");
                        assert_eq!(retry, prune, "{what}: only omitted children ask for the frame again");
                    }
                }
                assert_eq!(ctx.counter.work.laid_out, 0, "{what}: the lookup lays nothing out");
            }
        }
    }
}
