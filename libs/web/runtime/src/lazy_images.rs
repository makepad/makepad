#![forbid(unsafe_code)]
//! `<img loading=lazy>`: a picture far outside its document's view waits until layout or a
//! scroll brings it near. Only connected images wait; `new Image()` and eager images load at
//! once, and a picture that has started keeps going.
use crate::js_host::WebHost;
use crate::tree_build::layout_id;
use makepad_web_dom::{Namespace, NodeId};

/// How far outside the view, in viewports, a lazy picture starts loading.
const NEAR_VIEWPORTS: f32 = 1.5;

/// Whether `n` is a lazy `<img>` to hold back for now. A held one is kept, and the next layout
/// or scroll looks at it again ([`release_near`]).
pub(crate) fn defer(h: &mut WebHost, n: NodeId) -> bool {
    let hold = is_lazy(h, n) && view_gap(h, n).is_none();
    if hold { h.media.lazy_images.entry(n).or_default(); } else { h.media.lazy_images.remove(&n); }
    hold
}

/// Whether the `<iframe loading=lazy>` `n` is too far from view to load yet.
pub(crate) fn hold_frame(h: &WebHost, n: NodeId) -> bool {
    lazy_frame(h, n) && view_gap(h, n).is_none()
}

fn lazy_frame(h: &WebHost, n: NodeId) -> bool {
    let dom = &h.page.dom;
    h.config.enable_js && dom.is_element(n, Namespace::Html, "iframe") && h.scripts_allowed(h.owner_document(n))
        && dom.get_attr(n, "loading").is_some_and(|v| v.trim().eq_ignore_ascii_case("lazy"))
}

/// The held frames that came near their view or are no longer lazy; removed ones are forgotten.
pub(crate) fn due_frames(h: &mut WebHost) -> Vec<NodeId> {
    if h.frames.lazy.is_empty() { return Vec::new(); }
    let connected: Vec<NodeId> = h.frames.lazy.keys().copied().filter(|&n| h.is_in_active_doc(n)).collect();
    h.frames.lazy.retain(|n, _| connected.contains(n));
    let mut due: Vec<NodeId> = connected.into_iter().filter(|&n| !hold_frame(h, n)).collect();
    due.sort_by_key(|n| n.0);
    due
}

/// After a layout or a scroll: starts the held pictures that came near their view and drops
/// the ones that are no longer lazy. Those in view start first, so a subresource budget goes to
/// what shows. Costs one client rect per held picture.
pub(crate) fn release_near(h: &mut WebHost) {
    if h.media.lazy_images.is_empty() { return; }
    let (mut start, mut drop) = (Vec::new(), Vec::new());
    for &n in h.media.lazy_images.keys() {
        if !is_lazy(h, n) { drop.push(n); } else if let Some(gap) = view_gap(h, n) { start.push((gap, n)); }
    }
    for n in drop { h.media.lazy_images.remove(&n); }
    start.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1 .0.cmp(&b.1 .0)));
    for (_, n) in start {
        h.media.lazy_images.remove(&n);
        crate::media_js::image_src_changed(h, n);
    }
}

pub(crate) fn is_lazy(h: &WebHost, n: NodeId) -> bool {
    let dom = &h.page.dom;
    h.config.enable_js
        && dom.is_element(n, Namespace::Html, "img")
        && dom.get_attr(n, "loading").is_some_and(|v| v.trim().eq_ignore_ascii_case("lazy"))
        && !h.media.node_image.contains_key(&n)
        && h.is_in_active_doc(n)
}

/// How far `n`'s box in its own document's layout lies outside the view (0 in view), if within
/// [`NEAR_VIEWPORTS`] of it. No box yet (no layout, `display: none`) is not near.
fn view_gap(h: &WebHost, n: NodeId) -> Option<f32> {
    let tree = h.holder_tree(n)?;
    let r = tree.bounding_client_rect(layout_id(n))?;
    let (w, ht) = (tree.viewport.width, tree.viewport.height);
    let (mx, my) = (w * NEAR_VIEWPORTS, ht * NEAR_VIEWPORTS);
    let (dx, dy) = ((r.x - w).max(-(r.x + r.width)).max(0.0), (r.y - ht).max(-(r.y + r.height)).max(0.0));
    (dx <= mx && dy <= my).then_some(dx + dy)
}
