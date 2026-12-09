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
    let hold = is_lazy(h, n) && !near_view(h, n);
    if hold { h.media.lazy_images.insert(n); } else { h.media.lazy_images.remove(&n); }
    hold
}

/// After a layout or a scroll: starts the held pictures that came near their view and drops
/// the ones that are no longer lazy. Costs one client rect per held picture.
pub(crate) fn release_near(h: &mut WebHost) {
    if h.media.lazy_images.is_empty() { return; }
    let (mut start, mut drop) = (Vec::new(), Vec::new());
    for &n in &h.media.lazy_images {
        if !is_lazy(h, n) { drop.push(n); } else if near_view(h, n) { start.push(n); }
    }
    for n in drop { h.media.lazy_images.remove(&n); }
    for n in start {
        h.media.lazy_images.remove(&n);
        crate::media_js::image_src_changed(h, n);
    }
}

fn is_lazy(h: &WebHost, n: NodeId) -> bool {
    let dom = &h.page.dom;
    h.config.enable_js
        && dom.is_element(n, Namespace::Html, "img")
        && dom.get_attr(n, "loading").is_some_and(|v| v.trim().eq_ignore_ascii_case("lazy"))
        && !h.media.node_image.contains_key(&n)
        && h.is_in_active_doc(n)
}

/// Whether `n`'s box in its own document's layout lies within [`NEAR_VIEWPORTS`] of the view.
/// No box yet (no layout, `display: none`) is not near.
fn near_view(h: &WebHost, n: NodeId) -> bool {
    let Some(tree) = h.holder_tree(n) else { return false };
    let Some(r) = tree.bounding_client_rect(layout_id(n)) else { return false };
    let (w, ht) = (tree.viewport.width, tree.viewport.height);
    let (mx, my) = (w * NEAR_VIEWPORTS, ht * NEAR_VIEWPORTS);
    r.x + r.width >= -mx && r.x <= w + mx && r.y + r.height >= -my && r.y <= ht + my
}
