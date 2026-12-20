#![forbid(unsafe_code)]
//! Where a wheel is the page's business rather than the compositor's: the targets of
//! non-passive wheel listeners, and the boxes that carry a scene's wheel regions for them.

use crate::js_host::WebHost;
use crate::tree_build::{dom_node, layout_id, Styles, PSEUDO_ID_BASE};
use makepad_web_css::{Display, Position};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_layout::{LayoutNodeId, PaintableTree};
use makepad_web_types::WheelHandling;
use std::collections::{HashMap, HashSet};

// The targets, and the viewport rects a display list frame says them in, are the windowed
// paint cache's: one copy of each while both the list and the scene are published.
pub(crate) use crate::events_js::{non_passive_wheel_rects, wheel_targets, NonPassiveWheelTargets};

/// The boxes of the page's tree that carry a scene's wheel regions for `targets`: each
/// element's own box, its generated and viewport-fixed boxes, the boxes of what a boxless
/// element renders, and the `<iframe>` of a target inside a frame. The root box stands for the
/// whole viewport: for a listener that hears every wheel, and where a target's boxes cannot be
/// named one by one (layout pending, a box split in two). Sorted, so the same targets give
/// the same list every commit. O(elements × tree depth), plus the tree once for generated,
/// fixed and split boxes.
pub(crate) fn wheel_listeners(h: &WebHost, targets: &NonPassiveWheelTargets) -> Vec<(LayoutNodeId, WheelHandling)> {
    let Some(root) = h.paint_tree.nodes.first().and_then(|n| n.id) else { return Vec::new() };
    let nodes = match targets {
        NonPassiveWheelTargets::None => return Vec::new(),
        NonPassiveWheelTargets::FullViewport => return vec![(root, WheelHandling::Cancelable)],
        NonPassiveWheelTargets::Elements(nodes) => nodes,
    };
    let mut ids = Vec::new();
    if !nodes.iter().all(|&n| element_boxes(h, n, 0, &mut ids)) || !extra_box_ids(h, nodes, &mut ids) {
        return vec![(root, WheelHandling::Cancelable)];
    }
    ids.sort_unstable_by_key(|id| id.0);
    ids.dedup();
    ids.into_iter().map(|id| (id, WheelHandling::Cancelable)).collect()
}

/// Pushes the ids of the page's boxes a wheel over which reaches `n` (an element or a shadow
/// root); false when they cannot be named.
fn element_boxes(h: &WebHost, n: NodeId, depth: usize, out: &mut Vec<LayoutNodeId>) -> bool {
    let dom = &h.page.dom;
    let doc = h.owner_document(n);
    if frame_unrendered(h, doc) { return true; }
    if doc != h.page.doc { return frame_box(h, doc, out); }
    let (tree, styles, owners) = (&h.paint_tree, &h.styles, &h.owners);
    let shadow = dom.node(n).is_some_and(|x| x.is_shadow_root());
    if !shadow && dom.element_data(n).is_none() { return true; }
    let display = styles.elements.get(&n).map(|s| s.box_style.display);
    if display == Some(Display::None) { return true; }
    if styles.before.contains_key(&n) || styles.after.contains_key(&n) {
        out.extend(tree.nodes.iter().filter_map(|pn| pn.id)
            .filter(|id| id.0 >= PSEUDO_ID_BASE && dom_node(*id, owners) == Some(n)));
    }
    if let Some(index) = tree.index_of(layout_id(n)) { return whole_box(tree, index, out); }
    let slot = dom.element_data(n).is_some_and(|e| e.is_html("slot"));
    if !shadow && !slot && display != Some(Display::Contents) {
        return !layout_pending(h, doc) && unrendered(dom, styles, n);
    }
    if depth > MAX_CONTENTS_DEPTH { return false; }
    let kids: Vec<NodeId> = match dom.shadow_root(n).filter(|_| !shadow) {
        Some(root) => dom.children(root).collect(),
        None if slot => Some(dom.assigned_nodes(n, true)).filter(|a| !a.is_empty()).unwrap_or_else(|| dom.children(n).collect()),
        None => dom.children(n).collect(),
    };
    kids.into_iter().all(|c| if dom.element_data(c).is_some() {
        element_boxes(h, c, depth + 1, out)
    } else if dom.node(c).is_some_and(|x| x.is_text()) && dom.character_data(c).is_some_and(|t| !t.trim().is_empty()) {
        // The nearest box above the boxless `n` lays out its text.
        std::iter::successors(dom.parent(n).or_else(|| dom.shadow_host(n)), |&a| dom.parent(a).or_else(|| dom.shadow_host(a)))
            .find_map(|a| tree.index_of(layout_id(a))).is_some_and(|index| whole_box(tree, index, out))
    } else {
        true
    })
}

/// Pushes the id of box `index`, or of the box holding every fragment of one broken over
/// lines or columns; false when no box with an id holds it.
fn whole_box(tree: &PaintableTree, mut index: usize, out: &mut Vec<LayoutNodeId>) -> bool {
    loop {
        let n = &tree.nodes[index];
        if let Some(id) = n.id.filter(|_| n.fragment_count <= 1) {
            out.push(id);
            return true;
        }
        let Some(parent) = n.parent else { return false };
        index = parent;
    }
}

/// Pushes the box of the page's `<iframe>` that shows `doc`, a frame's document at any depth:
/// a wheel anywhere over the frame may be one its listener cancels.
fn frame_box(h: &WebHost, mut doc: NodeId, out: &mut Vec<LayoutNodeId>) -> bool {
    for _ in 0..=crate::frames::MAX_IFRAME_DEPTH {
        let Some(iframe) = h.frames.frame_of_doc(doc) else { return false };
        doc = h.owner_document(iframe);
        if doc != h.page.doc { continue; }
        return match h.paint_tree.index_of(layout_id(iframe)) {
            Some(index) => whole_box(&h.paint_tree, index, out),
            None => !layout_pending(h, doc) && unrendered(&h.page.dom, &h.styles, iframe),
        };
    }
    false
}

/// Pushes the viewport-fixed boxes under the page's targets in `nodes`, which their boxes'
/// overflow leaves out; false when one of the targets has a second box of the same id, which
/// a region per id does not cover.
fn extra_box_ids(h: &WebHost, nodes: &[NodeId], out: &mut Vec<LayoutNodeId>) -> bool {
    let targets: HashSet<NodeId> = nodes.iter().copied().filter(|&n| h.owner_document(n) == h.page.doc).collect();
    if targets.is_empty() { return true; }
    let (tree, styles, owners) = (&h.paint_tree, &h.styles, &h.owners);
    if targets.iter().all(|&t| styles.elements.get(&t).is_some_and(|s| s.box_style.display == Display::None)) { return true; }
    for (i, pn) in tree.nodes.iter().enumerate() {
        let Some(id) = pn.id else { continue };
        let fixed = is_paint_viewport_fixed(tree, i);
        let extra_split = id.0 < PSEUDO_ID_BASE && tree.index_of(id) != Some(i);
        if !fixed && !extra_split { continue; }
        let Some(owner) = dom_node(id, owners) else { continue };
        if extra_split {
            if targets.contains(&owner) { return false; }
        } else if has_ancestor_in(&h.page.dom, owner, &targets) {
            out.push(id);
        }
    }
    true
}

/// How deep `display: contents` elements nested in each other are followed; deeper, the
/// whole viewport is left to the page.
const MAX_CONTENTS_DEPTH: usize = 64;

fn has_ancestor_in(dom: &Dom, mut cur: NodeId, targets: &HashSet<NodeId>) -> bool {
    loop {
        if targets.contains(&cur) { return true; }
        let Some(up) = dom.parent(cur).or_else(|| dom.shadow_host(cur)) else { return false };
        cur = up;
    }
}

/// The laid-out tree, styles and owners of `doc`: the page's, or a shown frame's.
fn doc_render(h: &WebHost, doc: NodeId) -> Option<(&PaintableTree, &Styles, &HashMap<LayoutNodeId, NodeId>)> {
    if doc == h.page.doc { return Some((&h.paint_tree, &h.styles, &h.owners)); }
    let frame = h.frames.by_iframe.get(&h.frames.frame_of_doc(doc)?)?;
    Some((&frame.render.paint_tree, &frame.render.styles, &frame.render.owners))
}

/// Whether `doc` is inside an unrendered (`display: none`, unslotted, closed `<details>`) `<iframe>`.
fn frame_unrendered(h: &WebHost, mut doc: NodeId) -> bool {
    for _ in 0..=crate::frames::MAX_IFRAME_DEPTH {
        if doc == h.page.doc { return false; }
        let Some(iframe) = h.frames.frame_of_doc(doc) else { return true };
        let parent = h.owner_document(iframe);
        let Some((_, styles, _)) = doc_render(h, parent) else { return false };
        if !layout_pending(h, parent) && unrendered(&h.page.dom, styles, iframe) { return true; }
        doc = parent;
    }
    false
}

/// Whether `doc`'s laid-out tree lags its DOM or styles.
fn layout_pending(h: &WebHost, doc: NodeId) -> bool {
    h.dirty.layout_pending() || h.dirty.style
        || h.frames.frame_of_doc(doc).and_then(|f| h.frames.by_iframe.get(&f)).is_some_and(|f| f.render.dirty_layout)
}

/// Whether `n` lies where nothing renders: under `display: none`, in a shadow host's child no
/// slot takes, or in a closed `<details>` past its summary.
fn unrendered(dom: &Dom, styles: &Styles, n: NodeId) -> bool {
    let mut cur = Some(n);
    while let Some(x) = cur {
        if styles.elements.get(&x).is_some_and(|s| s.box_style.display == Display::None) { return true; }
        let parent = dom.parent(x);
        if let Some(p) = parent.filter(|_| dom.element_data(x).is_some()) {
            if dom.shadow_root(p).is_some() && dom.assigned_slot(x).is_none() { return true; }
            let closed = dom.element_data(p).is_some_and(|e| e.is_html("details") && e.attr("open").is_none());
            if closed && dom.children(p).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html("summary"))) != Some(x) {
                return true;
            }
        }
        cur = parent.or_else(|| dom.shadow_host(x));
    }
    false
}

/// Filter Effects 1 §2: `filter` on the document root does not form a fixed containing block.
fn is_paint_viewport_fixed(tree: &PaintableTree, i: usize) -> bool {
    let n = &tree.nodes[i];
    if n.style.box_style.position != Position::Fixed { return false; }
    let parent_cb = n.parent.is_some_and(|p| tree.nodes[p].style.box_style.establishes_abs_cb());
    if !parent_cb && !tree.is_viewport_fixed(i) { return false; }
    match n.parent {
        None => true,
        Some(0) => {
            let root = &tree.nodes[0].style.box_style;
            !(root.has_transform() || !root.fx.backdrop_filter.is_empty() || root.will_change(true))
        }
        Some(p) => !tree.nodes[p].style.box_style.establishes_abs_cb(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events_js::EventTargetKey;
    use crate::PageSession;
    use makepad_web_types as wt;

    const VIEW: wt::Size = wt::Size { width: 240., height: 160. };

    fn page(html: &str) -> PageSession {
        let mut s = PageSession::new(VIEW, crate::RuntimeConfig::default());
        s.handle_command(wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html: html.into() }, &mut wt::FixedTextMeasurer);
        s.poll_until_idle(&mut wt::FixedTextMeasurer, std::time::Duration::from_secs(5));
        s
    }

    fn js(s: &mut PageSession, source: &str) {
        s.handle_command(wt::PageCommand::EvalJs { id: 1, source: source.into() }, &mut wt::FixedTextMeasurer);
    }

    /// The listener boxes for the page's `onwheel` attributes, each one cancelable.
    fn boxes(s: &PageSession) -> Vec<LayoutNodeId> {
        let targets = wheel_targets(&s.host, s.dom().wheel_handler_elements().map(EventTargetKey::Node));
        wheel_listeners(&s.host, &targets).into_iter().map(|(id, handling)| {
            assert_eq!(handling, WheelHandling::Cancelable);
            id
        }).collect()
    }

    fn named(s: &PageSession, names: &[&str]) -> Vec<LayoutNodeId> {
        let mut ids: Vec<_> = names.iter().map(|name| layout_id(s.dom().get_element_by_id(s.host.page.doc, name).unwrap())).collect();
        ids.sort_unstable_by_key(|id| id.0);
        ids
    }

    #[test]
    fn listener_boxes_are_the_targets_own_or_the_root_for_the_whole_viewport() {
        let mut s = page("<body style='margin:0'><div id=a style='height:10px'><b id=fixed style='position:fixed;top:90px;width:20px;height:20px'></b></div>\
            <div id=c style='display:contents'><p id=p1 style='margin:0;height:5px'></p><p id=p2 style='margin:0;height:5px'></p></div>\
            <div id=gone style='display:none'></div>\
            <iframe id=f style='border:0;display:block;width:100px;height:40px' srcdoc=\"<body style='margin:0'><p id=q style='margin:0;height:5px'></p>\"></iframe></body>");
        let root = s.host.paint_tree.nodes[0].id.unwrap();
        assert_eq!(boxes(&s), []);
        // An element's own box, and the fixed box under it that its overflow leaves out.
        js(&mut s, "a.setAttribute('onwheel', 'x()')");
        assert_eq!(boxes(&s), named(&s, &["a", "fixed"]));
        // A boxless element: the boxes of what it renders. One that renders nothing: none.
        js(&mut s, "a.removeAttribute('onwheel'); c.setAttribute('onwheel', 'x()'); gone.setAttribute('onwheel', 'x()')");
        assert_eq!(boxes(&s), named(&s, &["p1", "p2"]));
        // A target inside a frame: the frame's box in the page.
        js(&mut s, "c.removeAttribute('onwheel'); f.contentDocument.getElementById('q').setAttribute('onwheel', 'x()')");
        assert_eq!(boxes(&s), named(&s, &["f"]));
        // A listener that hears every wheel: the root box, which stands for the viewport.
        js(&mut s, "document.body.setAttribute('onwheel', 'x()')");
        assert_eq!(boxes(&s), [root]);
        assert_eq!(wheel_listeners(&s.host, &NonPassiveWheelTargets::None), []);
    }
}
