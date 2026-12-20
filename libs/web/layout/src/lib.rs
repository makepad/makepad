#![forbid(unsafe_code)]

//! Headless CSS layout for the MakepadOS web browser.
//!
//! [`compute_layout`] takes a styled tree ([`LayoutInputNode`]) and a
//! viewport and returns a [`PaintableTree`]: every box with its border,
//! padding and content rectangles in document coordinates, its line boxes
//! and its scrollable overflow. Text is measured through the caller's
//! `TextMeasurer`, so the crate has no font, platform or GPU dependency.
//!
//! Block, inline, flex, grid and table formatting produce document-space
//! geometry. Scrolling, sticky offsets and transforms are resolved at paint time.
//!
//! [`LayoutTree`] keeps boxes across layouts: the caller edits it as its document
//! changes and lays out only what the edits reach.

mod align_util;
mod anchor_pos;
mod anchor_scroll;
mod bfc;
mod bfc_intrinsic;
mod bfc_floats;
mod bfc_wm;
pub mod custom_layout;
mod bidi;
mod bidi_line;
mod sizing;
mod sizing_l4;
mod margin_trim;
mod measure_cache;
mod frag_cache;
mod motion;
mod multicol;
mod multicol_frag;
mod multicol_balance;
mod multicol_walk;
mod text_box_trim;
mod text_combine;
mod multicol_abspos;
#[cfg(test)]
mod multicol_tests;
mod floats;
pub mod shape_geometry;
pub mod shaping;
pub mod svg;
mod inline_segs;
mod inline_segs_measure;
mod inline_intrinsic;
mod box_tree;
mod reversed_counters;
mod box_tree_anon;
mod ruby;
mod fieldset;
mod run_in;
mod first_letter;
mod first_line_descend;
mod flex;
mod flex_align;
mod gap_rules;
mod grid;
mod grid_place;
mod grid_size;
mod grid_subgrid;
mod grid_wm;
mod table;
mod table_borders;
mod ifc;
mod ifc_line;
mod ifc_balance;
mod ifc_wrap;
mod line_break;
mod line_clamp;
mod line_clamp_prune;
mod line_ellipsis;
mod text_hang;
mod text_transform;
mod input;
mod layout_tree;
mod paintable;
pub mod transform_3d;
mod positioned;
pub mod profile;
mod sticky;
mod scroll_state;
mod scrollbars;
mod font_cache;
mod writing_flex_pos;

pub use anchor_scroll::{AnchorReads, AnchorScroll};
pub use bfc::style_establishes_bfc;
pub use frag_cache::{LayoutFragCache, LayoutWork, PrevLayout, Reuse};
pub use input::{LayoutInputNode, LayoutNodeId, MarkerInput, NaturalDims, TableSpan};
pub use layout_tree::{
    BoxDamage, BoxKind, DamageKind, LayoutBox, LayoutPaintView, LayoutPass, LayoutTree, LayoutTreeMemory, NewBox,
    ReplacedInput, ResizeBoxes, StickyLayout, TreeError, GENERATED_ID_BASE,
};
pub use paintable::{CollapsedSeg, HighlightRange, LineBox, LineItem, PaintContent, PaintNode, PaintNodeRare, PaintableTree, TextFragment};
pub use profile::{LayoutContextKind, LayoutProfile, SlowLayoutElement};
pub use scroll_state::ScrollWatch;
pub use sticky::{clamp_sticky_offset, StickyClamp, StickyInsets, StickyScrollDep};

use makepad_web_types::{Point, Size, TextMeasurer};

/// Lays out the tree under `root` for a viewport of the given size.
///
/// Cost: one pass over the tree for block and inline content. A flex item
/// is laid out once more when it is stretched to a cross size its container
/// only learns from its items, and a column flex item once to measure its
/// content height.
pub fn compute_layout(
    root: &LayoutInputNode,
    viewport: Size,
    measurer: &mut dyn TextMeasurer,
) -> PaintableTree {
    layout_pass(root, viewport, measurer, None, None, Default::default()).0
}

/// Placement of the one subtree inside a local layout wrapper.
#[derive(Clone, Copy)]
pub enum LocalPlacement<'a> {
    /// Keep the old border origin, including when a margin that collapsed
    /// through a parent in the document stops at the synthetic wrapper.
    InPlace(&'a PaintNode),
    /// Resolve the position in the containing block, optionally against a
    /// previously laid out, untransformed in-flow anchor outside the subtree.
    Positioned { anchor: Option<&'a PaintNode> },
}

/// A local layout in a synthetic containing block. The viewport already
/// excludes the document's gutters.
pub fn compute_local_layout(root: &LayoutInputNode, viewport: Size, measurer: &mut dyn TextMeasurer, placement: LocalPlacement<'_>)
    -> (PaintableTree, LayoutWork) {
    let (tree, _, work) = layout_pass(root, viewport, measurer, None, None, Environment::Local(placement));
    (tree, work)
}

/// `compute_layout`, also timing the pass into `profile` when it is given: box-tree
/// construction, flattening, and the own time and box count of each formatting context, with
/// the slowest elements (see [`profile`]). With `None` this is `compute_layout`: no clock is
/// read. Profiling adds two clock reads and one stack push per box laid out.
pub fn compute_layout_profiled(
    root: &LayoutInputNode,
    viewport: Size,
    measurer: &mut dyn TextMeasurer,
    profile: Option<&mut LayoutProfile>,
) -> PaintableTree {
    layout_profiled(root, viewport, measurer, profile, None)
}

fn layout_profiled(
    root: &LayoutInputNode,
    viewport: Size,
    measurer: &mut dyn TextMeasurer,
    profile: Option<&mut LayoutProfile>,
    worklet: Option<&dyn custom_layout::LayoutWorklet>,
) -> PaintableTree {
    let environment = worklet.map_or(Environment::Document, Environment::Worklet);
    let Some(profile) = profile else {
        return layout_pass(root, viewport, measurer, None, None, environment).0;
    };
    let pass = profile::ProfiledPass::begin();
    let mut phases = [0u32; 2];
    let tree = layout_pass(root, viewport, measurer, Some(&mut phases), None, environment).0;
    *profile = pass.finish();
    [profile.box_tree_us, profile.flatten_us] = phases;
    tree
}

/// Layout with optional reuse of clean independent subtrees. Pass None to
/// start a sequence. See [`PrevLayout`] for the caller's invalidation contract.
pub fn compute_layout_with_cache(
    root: &LayoutInputNode,
    viewport: Size,
    measurer: &mut dyn TextMeasurer,
    prev: Option<PrevLayout<'_>>,
) -> (PaintableTree, LayoutFragCache) {
    let (tree, cache, _) = compute_layout_cached_profiled(root, viewport, measurer, prev, None);
    (tree, cache)
}

/// The same reuse decisions with and without profiling. Counters include retries and
/// gutter resolution, even when a later pass replaces the output of an earlier one.
pub fn compute_layout_cached_profiled(
    root: &LayoutInputNode, viewport: Size, measurer: &mut dyn TextMeasurer, prev: Option<PrevLayout<'_>>,
    profile: Option<&mut LayoutProfile>,
) -> (PaintableTree, LayoutFragCache, LayoutWork) {
    compute_layout_reusing(root, viewport, measurer, prev, Reuse::Independent, profile)
}

/// Like [`compute_layout_cached_profiled`], also allowing ordinary blocks
/// with an unchanged formatting context to be cached and reused.
pub fn compute_layout_reusing(
    root: &LayoutInputNode, viewport: Size, measurer: &mut dyn TextMeasurer, prev: Option<PrevLayout<'_>>,
    reuse: Reuse, profile: Option<&mut LayoutProfile>,
) -> (PaintableTree, LayoutFragCache, LayoutWork) {
    let mut phases = [0; 2];
    let pass = profile.as_ref().map(|_| profile::ProfiledPass::begin());
    let mut timed = profile.as_ref().map(|_| &mut phases);
    let frame = frag_cache::Frame::new(root, viewport, prev, true, reuse);
    let (mut tree, mut cache, mut work) = layout_pass(root, viewport, measurer, timed.as_deref_mut(), Some(Box::new(frame)), Default::default());
    if cache.is_none() {
        let frame = frag_cache::Frame::new(root, viewport, prev, false, reuse);
        let retry;
        (tree, cache, retry) = layout_pass(root, viewport, measurer, timed, Some(Box::new(frame)), Default::default());
        work += retry;
    }
    if let (Some(profile), Some(pass)) = (profile, pass) {
        *profile = pass.finish();
        [profile.box_tree_us, profile.flatten_us] = phases;
    }
    (tree, cache.expect("unpruned boxes always have their children"), work)
}

#[derive(Clone, Copy, Default)]
enum Environment<'a> {
    #[default]
    Document,
    Worklet(&'a dyn custom_layout::LayoutWorklet),
    Local(LocalPlacement<'a>),
}

/// One layout. `phases` takes the box-tree and flatten times of a profiled pass.
fn layout_pass(
    root: &LayoutInputNode,
    viewport: Size,
    measurer: &mut dyn TextMeasurer,
    mut phases: Option<&mut [u32; 2]>,
    frame: Option<Box<frag_cache::Frame<'_>>>,
    environment: Environment<'_>,
) -> (PaintableTree, Option<LayoutFragCache>, LayoutWork) {
    let mut bars = scrollbars::Plan::default();
    let reuse = frame.as_ref().map(|f| (f.reuse, f.prev));
    let (mut tree, mut cache, mut work) =
        layout_with_gutters(root, viewport, measurer, phases.as_deref_mut(), frame, environment, &mut bars);
    while bars.resolve(&tree) {
        // The last committed width may already include a vertical bar.
        // At equal widths prefer this pass: even newly edited subtrees
        // now have clean fragments under the same inline constraints.
        let unchanged = std::collections::HashSet::new();
        let frame = cache.as_ref().zip(reuse).map(|(cache, (reuse, prev))| {
            let prev = prev.filter(|p| p.tree.viewport.width != tree.viewport.width)
                .unwrap_or(PrevLayout { tree: &tree, cache, dirty_nodes: &unchanged });
            Box::new(frag_cache::Frame::new(root, viewport, Some(prev), false, reuse))
        });
        let pass;
        (tree, cache, pass) = layout_with_gutters(root, viewport, measurer, phases.as_deref_mut(), frame, environment, &mut bars);
        work += pass;
    }
    (tree, cache, work)
}

fn layout_with_gutters(
    root: &LayoutInputNode,
    viewport: Size,
    measurer: &mut dyn TextMeasurer,
    mut phases: Option<&mut [u32; 2]>,
    mut frame: Option<Box<frag_cache::Frame<'_>>>,
    environment: Environment<'_>,
    bars: &mut scrollbars::Plan,
) -> (PaintableTree, Option<LayoutFragCache>, LayoutWork) {
    let started = phases.is_some().then(std::time::Instant::now);
    let counters = reversed_counters::DeferredCounters::new(root);
    let worklet = match environment { Environment::Worklet(w) => Some(w), _ => None };
    let root_box = box_tree::build_planned(root, frame.as_mut().map(|frame| &mut frame.plan), Some(&counters), bars, worklet);
    if let (Some(phases), Some(started)) = (phases.as_deref_mut(), started) {
        phases[0] = phases[0].saturating_add(profile::micros(started));
    }
    let Some((root_box, named_scopes, context_children, mut deferred, orders)) = root_box else {
        let mut tree = PaintableTree::empty(viewport);
        if let LayoutInputNode::Element { style, .. } = root {
            let color = style.box_style.paint.background_color;
            if color.a > 0 {
                tree.canvas_background = color;
            }
        }
        let full_passes = usize::from(frame.as_ref().is_none_or(|f| f.prev.is_none()));
        return (tree, frame.map(|f| f.next), LayoutWork { full_passes, ..Default::default() });
    };
    let body_overflow = propagating_overflow(root).map(|(_, bs)| (bs.overflow_x, bs.overflow_y));
    let gutter = if matches!(environment, Environment::Local(_)) {
        // The wrapper is not a document scrollport. Inner scrollports
        // still resolve their own conditional bars through the box tree.
        Default::default()
    } else {
        bars.reserve(None, &root_box.style, body_overflow).edges(&root_box.style)
    };
    let viewport = Size::new((viewport.width - gutter.horizontal()).max(0.), (viewport.height - gutter.vertical()).max(0.));
    let mut ctx = bfc::Ctx { measurer, viewport, named_scopes, clamp: Default::default(), orthogonal_limit: None,
        fonts: Default::default(), frame, counter: Default::default() };
    ctx.counter.work.full_passes = usize::from(ctx.frame.as_ref().is_none_or(|f| f.prev.is_none()));
    ctx.fonts.record = ctx.frame.is_some();
    let frag = if root_box.is_out_of_flow() {
        let rtl = root_box.style.inherited.direction == makepad_web_css::Direction::Rtl;
        positioned::layout_abspos(&mut ctx, &root_box, viewport, rtl, Point::ZERO, None, false)
    } else if root_box.is_float() {
        let constraint = bfc::Constraint {
            cb_width: viewport.width,
            cb_height: Some(viewport.height),
            width: bfc::WidthMode::FitContent,
            forced_height: None,
            independent: true,
        };
        let mut f = bfc::layout_box(&mut ctx, &root_box, &constraint);
        let x = if root_box.style.box_style.float == makepad_web_css::Float::Right {
            viewport.width - f.size.width - f.margin.right
        } else {
            f.margin.left
        };
        f.pos = Point::new(x, f.margin.top);
        f
    } else {
        let constraint = bfc::Constraint {
            cb_width: viewport.width,
            cb_height: Some(viewport.height),
            width: bfc::WidthMode::Stretch,
            forced_height: None,
            independent: true,
        };
        let mut f = bfc::layout_box(&mut ctx, &root_box, &constraint);
        place_on_icb_start(&mut f, &root_box.style, viewport);
        f.pos = Point::new(f.margin.left, f.margin.top);
        f
    };
    if ctx.frame.as_ref().is_some_and(|f| f.retry) {
        return (PaintableTree::empty(viewport), None, ctx.counter.work);
    }
    let mut frag = if let Environment::Local(LocalPlacement::Positioned { anchor: Some(anchor) }) = environment {
        let mut container = frag;
        let mut prior = paintable::Frag::bare(anchor.id, 0, anchor.style.clone());
        let r = anchor.border_box;
        prior.pos = Point::new(r.x, r.y);
        prior.size = Size::new(r.width, r.height);
        // Only the positioning pass needs this geometry. The actual anchor
        // stays in its own tree, including its scroll and sticky ancestors.
        let at = container.children.len();
        container.children.push(prior);
        let mut placed = positioned::finish_positioned(&mut ctx, container);
        placed.children.remove(at);
        placed
    } else {
        positioned::finish_positioned(&mut ctx, frag)
    };
    deferred.attach_phantoms(&mut frag);
    if let Environment::Local(LocalPlacement::InPlace(old)) = environment {
        if let [child] = &mut frag.children[..] {
            // Place before flattening. Translating already rounded document
            // coordinates would round every descendant a second time.
            frag.pos = Point::new(old.border_box.x, old.border_box.y);
            child.pos = Point::ZERO;
        }
    }
    let started = phases.is_some().then(std::time::Instant::now);
    let mut fonts = std::mem::take(&mut ctx.fonts);
    if let Some(frame) = ctx.frame.as_mut() {
        frame.next.fonts = std::mem::take(&mut fonts.trace);
    }
    let origin = Point::new(gutter.left, gutter.top);
    let mut tree = paintable::flatten_pass(frag, viewport, origin, fonts.into_table(), &mut ctx.frame, orders);
    tree.apply_initial_scroll_targets(&deferred.scroll_targets);
    if let (Some(phases), Some(started)) = (phases, started) {
        phases[1] = phases[1].saturating_add(profile::micros(started));
    }

    context_children.attach(&mut tree);
    tree.body_overflow = body_overflow;
    // The canvas takes the root's background (a colour or an image), or else the body's.
    let root_bg = tree.nodes.first().map(|n| (n.style.box_style.paint.background_color, n.style.box_style.has_background_image()));
    if let Some((color, _image)) = root_bg.filter(|(c, i)| c.a > 0 || *i) {
        tree.canvas_background = color;
        tree.canvas_background_node = Some(0);
    } else if let Some((bid, bstyle)) = propagating_body_style(root) {
        let color = bstyle.box_style.paint.background_color;
        let image = bstyle.box_style.has_background_image();
        if color.a > 0 || image {
            tree.canvas_background = color;
            tree.canvas_background_node = tree.index_of(bid);
        }
    }
    let mut work = ctx.counter.work;
    if let Some(frame) = &ctx.frame {
        work.copied = frame.copied;
        work.reused_subtrees = frame.reused_subtrees;
    }
    (tree, ctx.frame.map(|f| f.next), work)
}

/// The ICB inherits the root writing mode. An oversized root overflows
/// toward inline-end, so the viewport can reach it with negative offsets
/// when lines begin at the physical right or bottom edge.
fn place_on_icb_start(f: &mut paintable::Frag<'_>, style: &makepad_web_css::ComputedStyle, viewport: Size) {
    let ws = style.inherited.writing_space();
    let reversed = ws.mode.is_inline_reversed(ws.dir);
    if ws.mode.is_block_rtl() || (!ws.inline_is_y() && reversed && f.size.width > viewport.width) {
        // Use the same percentage basis as the root constraint. An auto block margin is zero.
        f.margin.right = style.box_style.margin.right.resolve(viewport.width).unwrap_or(0.0);
        f.margin.left = viewport.width - f.size.width - f.margin.right;
    }
    if ws.inline_is_y() && reversed && f.size.height > viewport.height {
        f.margin.top = viewport.height - f.size.height - f.margin.bottom;
    }
}

/// The first body child is the only candidate for canvas/viewport propagation.
fn propagating_body_style(root: &LayoutInputNode) -> Option<(LayoutNodeId, &makepad_web_css::ComputedStyle)> {
    use makepad_web_css::{BoxStyle, Display};
    // Containment 2 §2: any containment on either element stops the propagation.
    let eligible = |s: &BoxStyle| {
        !s.has_paint_containment()
            && !s.has_layout_containment()
            && !s.has_style_containment()
            && !s.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::Contain))
                .is_some_and(|v| v.split_ascii_whitespace().any(|w| matches!(w, "size" | "inline-size")))
    };
    let LayoutInputNode::Element { tag, style, children, .. } = root else { return None };
    if !tag.eq_ignore_ascii_case("html") || !eligible(&style.box_style) { return None }
    let body = children.iter().find(|c| matches!(c, LayoutInputNode::Element { tag, .. } if tag.eq_ignore_ascii_case("body")))?;
    let LayoutInputNode::Element { id, style, .. } = body else { return None };
    (!matches!(style.box_style.display, Display::None | Display::Contents) && eligible(&style.box_style)).then_some((*id, style))
}

/// CSS Writing Modes 4 §8: the used `writing-mode` and `direction` of the root,
/// and so of the initial containing block, are those of the `body` child. Computed
/// values, which descendants inherit, keep their own.
pub(crate) fn apply_principal_writing_mode(root: &LayoutInputNode, style: &mut std::sync::Arc<makepad_web_css::ComputedStyle>) {
    let Some((_, body)) = propagating_body_style(root) else { return };
    let (mode, direction) = (body.inherited.writing_mode(), body.inherited.direction);
    if mode == style.inherited.writing_mode() && direction == style.inherited.direction {
        return;
    }
    let inherited = std::sync::Arc::make_mut(&mut std::sync::Arc::make_mut(style).inherited);
    inherited.direction = direction;
    let ext = inherited.ext.get_or_insert_with(Default::default);
    std::sync::Arc::make_mut(ext).set_extra(makepad_web_css::PropId::WritingMode, Some(mode.as_str().to_owned()));
}

/// CSS Overflow 3 §3.2: if the root `html` has `overflow: visible` on both axes
/// (and is not `display: none` or a containment root), overflow on its first
/// `body` child element propagates to the viewport (when that `body` generates
/// a box) and `body`'s used overflow becomes `visible`.
pub(crate) fn propagated_body(root: &LayoutInputNode) -> Option<LayoutNodeId> {
    propagating_overflow(root).map(|(id, _)| id)
}

fn propagating_overflow(root: &LayoutInputNode) -> Option<(LayoutNodeId, &makepad_web_css::BoxStyle)> {
    use makepad_web_css::{ContainerType, Display, Overflow};
    let LayoutInputNode::Element { style, .. } = root else { return None };
    let bs = &style.box_style;
    if bs.display == Display::None || bs.overflow_x != Overflow::Visible || bs.overflow_y != Overflow::Visible
        || bs.fx.container_type != ContainerType::Normal { return None }
    let (id, body) = propagating_body_style(root)?;
    let bs = &body.box_style;
    (bs.fx.container_type == ContainerType::Normal && (bs.overflow_x != Overflow::Visible || bs.overflow_y != Overflow::Visible))
        .then_some((id, bs))
}
