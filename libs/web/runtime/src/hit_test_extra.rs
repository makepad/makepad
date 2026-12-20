//! `elementFromPoint()`, `elementsFromPoint()` and `caretPositionFromPoint()` on paint's hit test:
//! - the elements of the boxes at a point, topmost first
//! - a `clip-path` that names an SVG `<clipPath>`, which paint takes for the whole box
//! - inlines around blocks, which have no box of their own there
#![forbid(unsafe_code)]

use crate::cssom_extra::geometry;
use crate::js_host::WebHost;
use crate::tree_build::{dom_node, layout_id};
use makepad_web_css::{ClipPath, ComputedStyle, Display, LengthPercentage, PointerEvents, PropId};
use makepad_web_dom::NodeId;
use makepad_web_layout::{LayoutNodeId, PaintableTree};
use makepad_web_paint::{hit_test, hit_test_excluding};
use makepad_web_types::{Point, Rect, Size};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Whether the pointer can meet a box of this style, which it does not when the box is inert.
pub(crate) fn takes_pointer(style: &ComputedStyle) -> bool {
    style.inherited.pointer_events != PointerEvents::None && !crate::focus_js::is_inert_style(style)
}

/// CSS 2.1 §9.2.1.1: the inline in the block `hit` that the point `at` of the document is in the
/// middle of: over the margin box of a block inside that inline, which breaks its line boxes.
fn inline_around_block(h: &WebHost, hit: NodeId, at: Point) -> Option<NodeId> {
    let (dom, styles, tree) = (&h.page.dom, h.holder_styles(hit)?, h.holder_tree(hit)?);
    dom.children(hit).find(|&child| {
        styles.elements.get(&child).is_some_and(|s| s.box_style.display == Display::Inline && takes_pointer(s))
            && dom.descendants(child).filter_map(|n| tree.find(layout_id(n))).any(|n| {
                let (m, r) = (&n.style.box_style.margin, n.border_box);
                let [top, right, bottom, left] = [&m.top, &m.right, &m.bottom, &m.left].map(|side| side.resolve(r.width).unwrap_or(0.0));
                n.style.box_style.display != Display::Inline
                    && Rect::new(r.x - left, r.y - top, r.width + left + right, r.height + top + bottom).contains(at)
            })
    })
}

/// Inserts split inline DOM ancestors (e.g. `<a>` wrapping `<h3>`) into `nodes`
/// for `elementsFromPoint` (CSS 2.1 block-in-inline).
pub(crate) fn insert_block_in_inline_ancestors(h: &WebHost, nodes: &mut Vec<NodeId>) {
    let dom = &h.page.dom;
    let styles = nodes.first().and_then(|&n| h.holder_styles(n)).unwrap_or(&h.styles);
    let mut out = Vec::with_capacity(nodes.len() + 4);
    let mut inserted = Vec::new();
    for &n in nodes.iter() {
        if inserted.contains(&n) { continue; }
        out.push(n);
        // What is around an element in an `<svg>` generates no boxes.
        if crate::svg_geometry::outer_svg(dom, n).is_some() { continue; }
        let mut cur = dom.parent(n);
        while let Some(p) = cur {
            if styles.elements.get(&p).is_some_and(|s| s.box_style.display == Display::Inline && takes_pointer(s)) {
                if !out.contains(&p) {
                    out.push(p);
                    inserted.push(p);
                }
                cur = dom.parent(p);
            } else {
                break;
            }
        }
    }
    *nodes = out;
}

/// The element of `scope`'s document painted at `pt`, in that document's viewport.
pub(crate) fn hit_test_dom(h: &mut WebHost, scope: NodeId, pt: Point) -> Option<NodeId> {
    let boxed = elements_boxed_at(h, scope, pt, 1).pop()?;
    Some(crate::svg_geometry::element_at(h, boxed, pt).unwrap_or(boxed))
}

/// The elements whose boxes are at `pt` in the viewport of `scope`'s document, topmost first
/// and at most `most`. An element is there once for each box it has, such as that of a
/// pseudo-element; an `<svg>` stands for what is drawn in it.
///
/// Cost: one indexed hit test for each box found, passing over the boxes found before it. The
/// tree is copied only to open what a 3D context turns away or to cut an SVG clip away, and,
/// where there is no index (a frame's document, a box scrolled with its anchor), to look below
/// the first box.
pub(crate) fn elements_boxed_at(h: &mut WebHost, scope: NodeId, pt: Point, most: usize) -> Vec<NodeId> {
    let doc = h.page.dom.composed_root(scope);
    let iframe = h.frames.frame_of_doc(doc);
    let mut found = Vec::new();
    // What a view transition draws covers the document.
    let drawn = h.vt_hit(doc, pt);
    found.extend(drawn.flatten());
    if drawn.is_some() && most == 1 { return found; }
    // The index does not follow a box that has scrolled with its anchor.
    let follows = |&i: &usize| h.paint_tree.nodes[i].anchor_scroll().is_some() && h.paint_tree.sticky_offset(i) != Point::ZERO;
    let indexed = iframe.is_none() && !h.paint_tree.out_of_flow_nodes.iter().any(follows);
    // The boxes found so far, which an indexed hit test passes over.
    let mut passed: HashSet<LayoutNodeId> = HashSet::new();
    // The tree with what is opened or cut away, and without an index the boxes found so far out
    // of the way.
    let mut below: Option<PaintableTree> = None;
    while found.len() < most {
        let hit = if indexed {
            let tree = below.as_ref().unwrap_or(&h.paint_tree);
            hit_test_excluding(tree, h.paint_cache.ensure_index(&h.paint_tree), pt, &mut |id| passed.contains(&id))
        } else {
            below.as_ref().or_else(|| h.holder_tree(doc)).and_then(|tree| hit_test(tree, pt))
        };
        let Some(hit) = hit else { break };
        let Some(tree) = below.as_ref().or_else(|| h.holder_tree(doc)) else { break };
        if let Some(open) = with_open_backs(tree, hit.node) {
            below = Some(open);
            continue;
        }
        let clips = clips_around(h, doc, tree, hit.node, pt);
        if let Some(clip) = clips.into_iter().find(|c| !crate::svg_geometry::clip_shows(h, c.element, &c.id, c.size, c.at)) {
            let Some(tree) = below.take().or_else(|| h.holder_tree(doc).cloned()) else { break };
            cut_away(below.insert(tree), clip.index);
            continue;
        }
        let Some((tree, owners)) = below.as_ref().or_else(|| h.holder_tree(doc)).zip(owners_of(h, doc)) else { break };
        if let Some(element) = dom_node(hit.node, owners) {
            let shown = crate::elem_image_map::retarget(h, tree, element, pt);
            if found.is_empty() { found.extend(inline_around_block(h, element, hit.point)); }
            // The element a transition draws is in the list already.
            if found.len() < most && drawn.is_none_or(|d| d != Some(shown)) { found.push(shown); }
        }
        if found.len() < most {
            if indexed {
                passed.insert(hit.node);
                continue;
            }
            let Some(tree) = below.take().or_else(|| h.holder_tree(doc).cloned()) else { break };
            put_out_of_the_way(below.insert(tree), hit.node);
        }
    }
    found
}

fn owners_of(h: &WebHost, doc: NodeId) -> Option<&HashMap<LayoutNodeId, NodeId>> {
    if doc == h.page.doc { return Some(&h.owners); }
    Some(&h.frames.by_iframe.get(&h.frames.frame_of_doc(doc)?)?.render.owners)
}

/// A box clipped by the SVG `<clipPath>` `id`.
struct SvgClip {
    index: usize,
    element: NodeId,
    id: String,
    /// The size of its border box, and the point tested from the corner of that.
    size: Size,
    at: Point,
}

/// The SVG clips on the box of `node` and on what it is painted inside of, at `pt` of the viewport.
fn clips_around(h: &WebHost, doc: NodeId, tree: &PaintableTree, node: LayoutNodeId, pt: Point) -> Vec<SvgClip> {
    let around = |&i: &usize| tree.nodes[i].stacking_parent().or(tree.nodes[i].parent);
    std::iter::successors(tree.index_of(node), around).filter_map(|index| {
        let n = &tree.nodes[index];
        let id = makepad_svg::values::parse_url_ref(n.style.box_style.ext.as_ref()?.extra(PropId::ClipPath)?)?;
        let (element, p) = (dom_node(n.id?, owners_of(h, doc)?)?, geometry::from_viewport(tree, index, pt)?);
        let at = Point::new(p.x - n.border_box.x, p.y - n.border_box.y);
        Some(SvgClip { index, element, id, size: Size::new(n.border_box.width, n.border_box.height), at })
    }).collect()
}

/// `tree` with the boxes open that nothing but the 3D context of `node` turns away from the viewer.
/// `backface-visibility` does not inherit: the pointer misses such a box, not what is in it
/// (WPT `preserve3d-backface-hit-test-2`). `None` when there is none, after a walk to the root
/// for a `node` in no 3D context.
fn with_open_backs(tree: &PaintableTree, node: LayoutNodeId) -> Option<PaintableTree> {
    let keeps_3d = |&i: &usize| tree.nodes[i].style.box_style.transform_style_preserve_3d();
    std::iter::successors(tree.nodes[tree.index_of(node)?].parent, |&i| tree.nodes[i].parent).find(keeps_3d)?;
    let turned = |&i: &usize| {
        let (n, bs) = (&tree.nodes[i], &tree.nodes[i].style.box_style);
        bs.fx.backface_hidden && !bs.has_transform() && n.parent.as_ref().is_some_and(keeps_3d) && geometry::turned_away(tree, i)
    };
    let backs: Vec<usize> = (0..tree.nodes.len()).filter(turned).collect();
    if backs.is_empty() { return None; }
    let mut tree = tree.clone();
    for i in backs {
        Arc::make_mut(&mut tree.nodes[i].style).box_style.fx_mut().backface_hidden = false;
        if let Some(id) = tree.nodes[i].id { put_out_of_the_way(&mut tree, id); }
    }
    Some(tree)
}

/// Clips the box `index` and all that is painted in it to nothing.
fn cut_away(tree: &mut PaintableTree, index: usize) {
    let bs = &mut Arc::make_mut(&mut tree.nodes[index].style).box_style;
    bs.fx_mut().clip_path = ClipPath::Polygon { even_odd: false, points: vec![(LengthPercentage::Px(0.0), LengthPercentage::Px(0.0)); 3] };
    if let Some(ext) = &mut bs.ext { ext.set_extra(PropId::ClipPath, None); }
}

/// Lets the pointer through the box of `node` and the anonymous boxes that stand for it.
fn put_out_of_the_way(tree: &mut PaintableTree, node: LayoutNodeId) {
    for i in 0..tree.nodes.len() {
        let named = std::iter::successors(Some(i), |&i| tree.nodes[i].parent).find_map(|i| tree.nodes[i].id);
        if named == Some(node) && tree.nodes[i].style.inherited.pointer_events != PointerEvents::None {
            Arc::make_mut(&mut Arc::make_mut(&mut tree.nodes[i].style).inherited).pointer_events = PointerEvents::None;
        }
    }
}
