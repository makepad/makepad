#![forbid(unsafe_code)]
//! What an iframe shows for a response that is not a document: its MIME type sniffed from the
//! `Content-Type` and the URL, and an image response shown as an HTML image document. Also the
//! `<img>` elements of a frame document, whose loads hold the frame's `load` event.

use super::complete_frame_load;
use crate::session::Events;
use makepad_web_dom::NodeId;
use makepad_web_net::Url;

/// Whether a frame response of `mime` is shown as an image document: a raster picture (an SVG
/// image is a document of its own).
pub(crate) fn is_image_document_mime(mime: &str) -> bool {
    mime.starts_with("image/") && mime != "image/svg+xml"
}

/// The HTML image document (HTML §7.4.2) that shows the picture at `url`: one `<img>` with no
/// page margin. An image document always shows the picture upright as its EXIF says (CSS
/// Images 3 §5.1), whatever `image-orientation` the embedding element has.
pub(crate) fn image_document_html(url: &Url) -> String {
    format!(
        "<!doctype html><html><head><style>html,body{{margin:0;padding:0;background:transparent}}\
         img{{display:block;image-orientation:from-image}}</style></head><body><img src=\"{}\"></body></html>",
        crate::session::escape(&url.to_string())
    )
}

/// The MIME type a frame response is shown as: its `Content-Type`, else one known from the URL's
/// extension, else HTML.
pub(crate) fn sniff_mime(content_type: Option<&str>, url: &Url) -> String {
    let raw = content_type
        .map(|t| t.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !raw.is_empty() && raw != "application/octet-stream" {
        return raw;
    }
    let path = url.path().to_ascii_lowercase();
    if path.ends_with(".xhtml") || path.ends_with(".xht") {
        "application/xhtml+xml".into()
    } else if path.ends_with(".xml") {
        "application/xml".into()
    } else if path.ends_with(".svg") {
        "image/svg+xml".into()
    } else if path.ends_with(".png") {
        "image/png".into()
    } else if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        "image/jpeg".into()
    } else if path.ends_with(".gif") {
        "image/gif".into()
    } else if path.ends_with(".bmp") {
        "image/bmp".into()
    } else if path.ends_with(".webp") {
        "image/webp".into()
    } else if path.ends_with(".ico") {
        "image/x-icon".into()
    } else if path.ends_with(".css") {
        "text/css".into()
    } else if path.ends_with(".txt") {
        "text/plain".into()
    } else if raw.is_empty() || path.ends_with(".html") || path.ends_with(".htm") {
        "text/html".into()
    } else {
        raw
    }
}

/// Discovers `<img>` elements and image buttons inside an iframe document, starts fetching them,
/// and returns `true` when the iframe must wait for pending images before firing `load`.
pub(crate) fn discover_frame_images(
    session: &mut crate::session::PageSession,
    iframe: NodeId,
    doc: NodeId,
    load_id: u64,
    events: &mut Events,
) -> bool {
    let base = session.host.document_base(doc);
    let imgs: Vec<(NodeId, String)> = session
        .host
        .page
        .dom
        .descendants(doc)
        .filter_map(|n| {
            let e = session.host.page.dom.element_data(n)?;
            if !e.is_html("img") && !crate::svg_embed::is_image_button(e) {
                return None;
            }
            let src = e.attr("src")?.to_owned();
            Some((n, src))
        })
        .collect();
    let mut pending = std::collections::HashSet::new();
    for (img, raw) in imgs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(url) = Url::parse_with_base(trimmed, &base) else {
            continue;
        };
        if Url::contains_dangling_markup(&raw) && matches!(url.scheme(), "http" | "https") {
            continue;
        }
        if crate::lazy_images::defer(&mut session.host, img) {
            continue;
        }
        let key = url.to_string();
        let cors = crate::session_ext::CorsSetting::from_attr(session.host.page.dom.get_attr(img, "crossorigin"));
        let idx = session.host.request_image_for(doc, url, cors);
        session.host.media.node_image.insert(img, idx);
        crate::media_js::register_img_waiter(&mut session.host, img, idx, &key);
        if matches!(
            session.host.page.pictures.states.get(idx),
            Some(crate::tree_build::ImageState::Pending)
        ) {
            pending.insert(idx);
        }
    }
    if pending.is_empty() {
        return false;
    }
    session.host.frames.pending_images.insert(iframe, (load_id, pending));
    session.after_turn(events);
    true
}

/// The pictures a frame document's inline CSS names also hold its `load` event: styles the
/// frame before its first layout, which asks for them. Costs one scan of the frame's
/// elements, and the style pass only when one of them writes a `url(`.
pub(crate) fn hold_load_for_css_images(
    session: &mut crate::session::PageSession,
    iframe: NodeId,
    doc: NodeId,
    load_id: u64,
    events: &mut Events,
) {
    let dom = &session.host.page.dom;
    let names_url = dom.descendants(doc).any(|n| dom.element_data(n).is_some_and(|e| {
        e.attr("style").is_some_and(|css| css.contains("url("))
            || e.is_html("style") && dom.text_content(n).contains("url(")
    }));
    if !names_url { return; }
    let size = session.host.frame_viewport_size(iframe);
    let now = session.host.clock.now();
    session.host.sync_frame_styles(iframe, size, now);
    request_unpainted_images(&mut session.host, iframe, doc);
    let page = &session.host.page;
    let waiting: Vec<usize> = page.image_meta.iter()
        .filter(|&(&i, &(of, _))| of == doc && matches!(page.pictures.states[i], crate::tree_build::ImageState::Pending))
        .map(|(&i, _)| i)
        .collect();
    if waiting.is_empty() { return; }
    let pending = session.host.frames.pending_images.entry(iframe).or_insert_with(|| (load_id, Default::default()));
    pending.1.extend(waiting);
    session.after_turn(events);
}

/// `list-style-image` and `cursor` pictures, which layout reads from no image layer.
fn request_unpainted_images(host: &mut crate::js_host::WebHost, iframe: NodeId, doc: NodeId) {
    let Some(frame) = host.frames.by_iframe.get(&iframe) else { return };
    let raws: Vec<String> = frame.render.styles.elements.values()
        .flat_map(|style| {
            let cursor = style.inherited.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::Cursor));
            [crate::tree_build::carousel::list_style_image(style), cursor]
        })
        .flatten()
        .filter(|css| css.contains("url("))
        .flat_map(|css| crate::tree_build::build_images::image_list_sources(css).into_iter().flatten().map(|s| s.url))
        .collect();
    let base = host.document_base(doc);
    for raw in raws {
        if raw.trim().is_empty() || host.page.pictures.background_urls.contains_key(&raw) { continue; }
        let Ok(url) = Url::parse_with_base(&raw, &base) else { continue };
        let index = host.request_css_image_in(doc, url, None);
        host.page.pictures.background_urls.insert(raw, index);
    }
}

/// Notifies iframes waiting on `image_idx` when that image finishes decoding or fails.
pub(crate) fn frame_image_arrived(
    session: &mut crate::session::PageSession,
    image_idx: usize,
    events: &mut Events,
) {
    let mut ready = Vec::new();
    for (&iframe, (load_id, set)) in &mut session.host.frames.pending_images {
        if set.remove(&image_idx) {
            if let Some(f) = session.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.active && f.load_id == *load_id
                && f.ready_state != crate::scripts::ReadyState::Complete && f.responsive_opted_in) {
                f.needs_responsive_measure = true;
                session.host.dirty.layout = true;
            }
            if set.is_empty() { ready.push((iframe, *load_id)); }
        }
    }
    let page_doc = session.document;
    for (iframe, load_id) in ready {
        session.host.frames.pending_images.remove(&iframe);
        if session.document != page_doc {
            break;
        }
        let win = session
            .host
            .frames
            .by_iframe
            .get(&iframe)
            .filter(|f| f.active && f.load_id == load_id)
            .map(|f| f.window());
        if let Some(win) = win {
            complete_frame_load(session, iframe, load_id, win, page_doc, events);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iframe_jpeg_synthesizes_image_document_with_from_image_orientation() {
        let url = Url::parse("https://example.test/photos/a\"b.JPG").unwrap();
        assert_eq!(sniff_mime(None, &url), "image/jpeg", "a .jpg URL with no Content-Type is a JPEG");
        assert_eq!(sniff_mime(Some("application/octet-stream"), &url), "image/jpeg", "octet-stream defers to the extension");
        assert_eq!(sniff_mime(Some("Image/JPEG; charset=x"), &Url::parse("https://example.test/x").unwrap()), "image/jpeg",
            "the Content-Type's essence wins, lowercased");
        for (mime, shown) in [("image/jpeg", true), ("image/png", true), ("image/webp", true), ("image/svg+xml", false), ("text/html", false)] {
            assert_eq!(is_image_document_mime(mime), shown, "{mime}");
        }
        let html = image_document_html(&url);
        assert!(html.contains("img{display:block;image-orientation:from-image}"),
            "the image document shows the picture upright whatever the embedder's image-orientation: {html}");
        assert!(html.contains("html,body{margin:0;padding:0;background:transparent}"), "no page margin: {html}");
        assert!(html.contains("<img src=\"https://example.test/photos/a%22b.JPG\">") || html.contains("a&quot;b.JPG"),
            "the URL is escaped into one attribute: {html}");
        assert_eq!(html.matches("<img").count(), 1, "one image element");
    }
}
