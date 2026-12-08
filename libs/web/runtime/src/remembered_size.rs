//! Sizes one rendering update measures for the next layout (CSS Sizing 4), taken at the
//! ResizeObserver step, after layout:
//! - the last remembered size (§5.2.1) of a box with `contain-intrinsic-size: auto ...`, which
//!   sizes it while it skips its contents (`content-visibility: hidden`);
//! - the natural size of a responsive `<iframe>` (§7, `frame-sizing`): its child document's
//!   content size, when that document opts in with `<meta name="responsive-embedded-sizing"
//!   content="allow-origins=...">` in its `<head>` and the list admits the embedder's origin.
//!
//! Both live in `Pictures` (`tree_build.rs`), which the layout input reads. A changed natural
//! size costs one more layout of the page in the same update (bounded: one pass, not a loop).
//! Cost: one pass over the rendered elements' styles per laid-out update for remembered sizes
//! (a lookup in each box's extra properties), and one look at each active frame.
use crate::js_host::WebHost;
use crate::tree_build::layout_id;
use makepad_web_css::{ComputedStyle, ContainIntrinsicAxis, PropId};
use makepad_web_dom::{Dom, ElementData, NodeId};
use makepad_web_net::{Origin, Url};
use makepad_web_types::Size;
use std::collections::HashMap;

/// The axis `frame-sizing` takes from the child document: `Some(true)` width, `Some(false)` height.
fn frame_axis(style: &ComputedStyle) -> Option<bool> {
    let value = style.box_style.ext.as_ref()?.extra(PropId::FrameSizing)?;
    let vertical = style.inherited.writing_mode().is_vertical();
    match value {
        "content-width" => Some(true),
        "content-height" => Some(false),
        "content-inline-size" => Some(!vertical),
        "content-block-size" => Some(vertical),
        _ => None,
    }
}

/// The natural size of a replaced element without a resource (300 x 150), with a responsive
/// `<iframe>`'s `frame-sizing` axis taken from its child document's measured size.
pub(crate) fn frame_natural_size(data: &ElementData, style: &ComputedStyle, natural: Option<Size>) -> Size {
    let mut size = Size::new(300.0, 150.0);
    if let (true, Some(n), Some(width)) = (data.is_html("iframe"), natural, frame_axis(style)) {
        if width { size.width = n.width } else { size.height = n.height }
    }
    size
}

/// A box that skips its contents with `contain-intrinsic-size: auto ...` on an axis is sized by
/// its last remembered size there (§5.2).
pub(crate) fn apply_remembered(used: &mut ComputedStyle, size: Size) {
    if !used.box_style.skips_contents() { return; }
    for (width, id, px) in [(true, PropId::ContainIntrinsicWidth, size.width), (false, PropId::ContainIntrinsicHeight, size.height)] {
        if matches!(used.box_style.contain_intrinsic(width), ContainIntrinsicAxis::AutoNone | ContainIntrinsicAxis::AutoLength(_)) {
            used.box_style.ext.get_or_insert_with(Default::default).set_extra(id, Some(format!("{px}px")));
        }
    }
}

fn has_auto(style: &ComputedStyle) -> bool {
    [true, false].iter().any(|&w| matches!(style.box_style.contain_intrinsic(w), ContainIntrinsicAxis::AutoNone | ContainIntrinsicAxis::AutoLength(_)))
}

/// One source of an `allow-origins=` list against the embedder's origin: `*`, `'self'` (the
/// embedded document's own origin), a scheme (`https:`), or `scheme://host[:port]` whose host
/// may start with `*.` for any subdomain.
fn source_allows(source: &str, embedder: &Origin, own: &Origin) -> bool {
    let Origin::Tuple { scheme, host, port } = embedder else { return false };
    match source {
        "*" => matches!(scheme.as_str(), "http" | "https"),
        "'self'" => embedder.same_origin(own),
        s if s.ends_with(':') && !s.contains('/') => s[..s.len() - 1].eq_ignore_ascii_case(scheme),
        s => {
            let Some((src_scheme, rest)) = s.split_once("://") else { return false };
            let (src_host, src_port) = match rest.rsplit_once(':') {
                Some((h, p)) => (h, p.parse::<u16>().ok()),
                None => (rest, None),
            };
            let default_port = if scheme == "https" { 443 } else { 80 };
            let host_ok = match src_host.strip_prefix("*.") {
                Some(suffix) => host.len() > suffix.len() && host.ends_with(suffix)
                    && host.as_bytes()[host.len() - suffix.len() - 1] == b'.',
                None => src_host.eq_ignore_ascii_case(host),
            };
            src_scheme.eq_ignore_ascii_case(scheme) && host_ok && src_port.unwrap_or(default_port) == *port
        }
    }
}

/// Whether the document `doc` (at `url`) lets `embedder` size its frame to its content.
fn opted_in(dom: &Dom, doc: NodeId, url: &Url, embedder: &Origin) -> bool {
    let Some(head) = dom.document_element(doc).and_then(|html| dom.children(html).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html("head")))) else { return false };
    let own = url.origin();
    dom.children(head).filter_map(|c| dom.element_data(c)).filter(|e| e.is_html("meta") && e.attr("name") == Some("responsive-embedded-sizing"))
        .filter_map(|e| e.attr("content")?.strip_prefix("allow-origins="))
        .any(|list| list.split_ascii_whitespace().any(|s| s != "'none'" && source_allows(s, embedder, &own)))
}

impl WebHost {
    /// Records last remembered sizes (after a layout) and responsive frames' natural sizes. True
    /// when a natural size changed: the page needs one more layout.
    pub(crate) fn sync_rendered_sizes(&mut self, laid_out: bool) -> bool {
        if laid_out { self.record_remembered_sizes(); }
        self.sync_responsive_frames()
    }

    fn record_remembered_sizes(&mut self) {
        let (styles, tree, dom) = (&self.styles.elements, &self.paint_tree, &self.page.dom);
        let remembered = &mut self.page.pictures.remembered;
        remembered.retain(|n, _| dom.node(*n).is_some() && styles.get(n).is_none_or(has_auto));
        for (&node, _) in styles.iter().filter(|(_, s)| has_auto(s) && !s.box_style.skips_contents()) {
            if let Some(b) = tree.find(layout_id(node)) {
                remembered.insert(node, Size::new(b.content_box.width, b.content_box.height));
            }
        }
    }

    fn sync_responsive_frames(&mut self) -> bool {
        let mut natural = HashMap::new();
        for (&iframe, frame) in self.frames.by_iframe.iter().filter(|(_, f)| f.active) {
            let parent_doc = self.owner_document(iframe);
            let (styles, embedder) = if parent_doc == self.page.doc {
                (&self.styles, self.page.origin.clone())
            } else {
                let Some(parent) = self.frames.frame_of_doc(parent_doc).and_then(|p| self.frames.by_iframe.get(&p)) else { continue };
                (&parent.render.styles, parent.url.origin())
            };
            if styles.elements.get(&iframe).and_then(frame_axis).is_none() || !opted_in(&self.page.dom, frame.doc, &frame.url, &embedder) { continue; }
            let Some(root) = frame.render.paint_tree.root() else { continue };
            natural.insert(iframe, Size::new(root.border_box.right().max(0.0), root.border_box.bottom().max(0.0)));
        }
        if natural == self.page.pictures.frame_natural { return false; }
        // The holder of a changed frame lays out again: the page, or the frame that holds it.
        let changed: Vec<NodeId> = natural.iter().filter(|(n, s)| self.page.pictures.frame_natural.get(n) != Some(s))
            .map(|(n, _)| *n).chain(self.page.pictures.frame_natural.keys().filter(|n| !natural.contains_key(n)).copied()).collect();
        for iframe in changed {
            let parent_doc = self.owner_document(iframe);
            if let Some(parent) = self.frames.frame_of_doc(parent_doc).and_then(|p| self.frames.by_iframe.get_mut(&p)) {
                parent.render.dirty_layout = true;
            }
        }
        self.page.pictures.frame_natural = natural;
        self.dirty.layout = true;
        true
    }
}
