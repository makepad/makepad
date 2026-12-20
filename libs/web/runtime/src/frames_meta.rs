#![forbid(unsafe_code)]
//! Responsive embedded sizing opt-in belongs to one child document load.
use super::*;
use makepad_web_dom::Dom;
use makepad_web_net::Origin;

pub(super) fn install(vm: &mut Vm, h: &WebHost) {
    let proto = h.bootstrap_root_proto("HTMLMetaElement");
    reflected_attrs!(vm, proto, get_string, set_iframe_attr; "name" => "name", "content" => "content");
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
                Some((h, p)) => match p.parse::<u16>() { Ok(port) => (h, Some(port)), Err(_) => return false },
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

pub(crate) fn body_exists(dom: &Dom, doc: NodeId) -> bool {
    dom.document_element(doc).is_some_and(|html| dom.children(html).any(|n| {
        dom.element_data(n).is_some_and(|e| e.is_html("body") || e.is_html("frameset"))
    }))
}

fn scan_pre_body_meta(dom: &Dom, doc: NodeId, embedder: &Origin, own: &Origin) -> bool {
    let admits = |n| {
        let Some(meta) = dom.element_data(n).filter(|e| e.is_html("meta")) else { return false };
        if !meta.attr("name").is_some_and(|s| s.eq_ignore_ascii_case("responsive-embedded-sizing")) { return false; }
        let Some((key, list)) = meta.attr("content").and_then(|s| s.trim_ascii().split_once('=')) else { return false };
        key == "allow-origins" && list.split_ascii_whitespace().any(|s| source_allows(s, embedder, own))
    };
    let Some(html) = dom.document_element(doc) else { return false };
    for n in dom.children(html) {
        let Some(el) = dom.element_data(n) else { continue };
        if el.is_html("body") || el.is_html("frameset") { break; }
        if admits(n) || el.is_html("head") && dom.descendants(n).any(admits) { return true; }
    }
    false
}

fn checkpoint(h: &mut WebHost, iframe: NodeId, parser_inserted: bool, done: bool) {
    let Some(f) = h.frames.by_iframe.get(&iframe).filter(|f| f.active && !f.responsive_head_closed) else { return };
    let body = body_exists(&h.page.dom, f.doc);
    let latch = !f.responsive_opted_in && (parser_inserted || !body)
        && scan_pre_body_meta(&h.page.dom, f.doc, &h.document_origin(h.owner_document(iframe)), &h.document_origin(f.doc));
    let Some(frame) = h.frames.by_iframe.get_mut(&iframe) else { return };
    frame.responsive_head_closed = body || done;
    if latch {
        frame.responsive_opted_in = true;
        frame.needs_responsive_measure = true;
        h.dirty.layout = true;
    }
}

/// A parser step may have consumed the entire head and body before yielding to the host.
pub(crate) fn parser_meta_checkpoint(h: &mut WebHost, iframe: NodeId, done: bool) {
    checkpoint(h, iframe, true, done);
    // `document.close()` ends an opened document without the frame load that follows its
    // `<meta http-equiv=refresh>`; every other end of parsing leaves a parser or an XML document.
    let closed = done && h.frames.by_iframe.get(&iframe)
        .is_some_and(|f| f.active && f.parser.is_none() && !h.documents.xml.contains(&f.doc));
    if closed { crate::frames_nav::follow_frame_refresh(h, iframe); }
}

pub(crate) fn latch_responsive_meta(h: &mut WebHost, iframe: NodeId) {
    checkpoint(h, iframe, false, false);
}

pub(crate) fn after_frame_script(h: &mut WebHost, iframe: NodeId, load: u64) {
    if h.frames.by_iframe.get(&iframe).is_some_and(|f| f.active && f.load_id == load && f.parser.is_some()) {
        latch_responsive_meta(h, iframe);
    }
}

pub(crate) fn clear_cross_origin_size(h: &mut WebHost, iframe: NodeId, url: &Url) {
    if !h.page.pictures.frame_natural.contains_key(&iframe) { return; }
    let target = if url.scheme() == "about" && matches!(url.path(), "blank" | "srcdoc") {
        h.document_origin(h.owner_document(iframe))
    } else { url.origin() };
    let Some(f) = h.frames.by_iframe.get(&iframe) else { return };
    if !target.same_origin(&h.document_origin(f.doc)) {
        h.page.pictures.frame_natural.remove(&iframe);
        let doc = h.owner_document(iframe);
        if let Some(parent) = h.frames.frame_of_doc(doc).and_then(|id| h.frames.by_iframe.get_mut(&id)) {
            parent.render.dirty_layout = true;
        }
        h.dirty.layout = true;
    }
}
