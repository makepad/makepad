#![forbid(unsafe_code)]
//! Pictures named by URL inside the SVG sources the page hands the renderer.
//!
//! The renderer has no network: an `<feImage href="picture.png">` in an inline `<svg>` (or the
//! document's `<defs>` picture built from them) is fetched here like any picture, and once
//! decoded its `href` is rewritten to `makepad-image-handle:<handle>`, which the software filter
//! draws from its uploaded pixels. A `mask-image` / `mask` naming an SVG document is fetched the
//! same way and inlined as a `data:` URL, which the mask renderer parses, and a `clip-path`
//! naming a `<clipPath>` of another document gets a copy of that element. A source whose
//! pictures are still loading is kept and published again when they arrive.
//!
//! Cost: one scan of each published SVG source that has an `<feImage>`, a `mask` or a
//! `clip-path`.

use crate::js_host::WebHost;
use crate::tree_build::ImageState;
use crate::{ResourceOp, RuntimeEvent};
use makepad_web_net::Url;

/// The `href` prefix the software filter reads as an uploaded picture's handle.
pub(crate) const IMAGE_HANDLE_HREF: &str = "makepad-image-handle:";

/// `source` with its external pictures inlined (see the module comment); `None` when it has
/// none. The flag tells whether any is still loading.
fn rewrite(host: &mut WebHost, source: &str) -> Option<(String, bool)> {
    let fe = rewrite_fe_images(host, source);
    let (fe_source, fe_pending) = match &fe {
        Some((s, p)) => (s.as_str(), *p),
        None => (source, false),
    };
    let masked = rewrite_masks(host, fe_source);
    let (mask_source, mask_pending) = match &masked {
        Some((s, p)) => (s.as_str(), *p || fe_pending),
        None => (fe_source, fe_pending),
    };
    let clipped = rewrite_clips(host, mask_source);
    let (clip_source, clip_pending) = match &clipped {
        Some((s, p)) => (s.as_str(), *p || mask_pending),
        None => (mask_source, mask_pending),
    };
    match rewrite_filters(host, clip_source) {
        Some((s, p)) => Some((s, p || clip_pending)),
        None => clipped.or(masked).or(fe),
    }
}

/// The `url()`s of the `prop` declarations and presentation attributes in SVG markup
/// `source` (`prop` also matches `prop-image`): the byte range of each one's contents and its
/// unquoted value.
fn property_urls(source: &str, prop: &str) -> Vec<(usize, usize, String)> {
    let lower = source.to_ascii_lowercase();
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(start) = lower[at..].find(prop).map(|i| i + at) {
        at = start + prop.len();
        let rest = &lower[at..];
        let after = rest.strip_prefix("-image").unwrap_or(rest);
        let skip = rest.len() - after.len();
        let after_trim = after.trim_start();
        let Some(value_start) = after_trim.strip_prefix(':').or_else(|| after_trim.strip_prefix("=\"")).or_else(|| after_trim.strip_prefix("='")) else { continue };
        let decl = at + skip + (after.len() - value_start.len());
        // The value ends at `;`, a quote, `>` or `}` outside parentheses (a `data:` URL holds `;`).
        let mut depth = 0i32;
        let end = lower[decl..].char_indices().find(|&(_, c)| {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            depth <= 0 && matches!(c, ';' | '"' | '\'' | '>' | '}')
        }).map_or(lower.len(), |(i, _)| i + decl);
        let mut u = decl;
        while let Some(open) = lower[u..end].find("url(").map(|i| i + u + 4) {
            let Some(close) = lower[open..end].find(')').map(|i| i + open) else { break };
            u = close;
            let raw = source[open..close].trim().trim_start_matches("&quot;").trim_end_matches("&quot;");
            found.push((open, close, raw.trim_matches(|c| c == '"' || c == '\'').trim().to_owned()));
        }
        at = end.max(at);
    }
    found
}

/// `source` with each `filter: url(doc.svg#f)` naming a filter of another SVG document
/// pointed, once that document has arrived, at it as a `data:` URL.
fn rewrite_filters(host: &mut WebHost, source: &str) -> Option<(String, bool)> {
    if !source.to_ascii_lowercase().contains("filter") {
        return None;
    }
    let (mut out, mut last, mut pending, mut changed) = (String::with_capacity(source.len()), 0, false, false);
    for (open, close, value) in property_urls(source, "filter") {
        let Some((doc, id)) = value.split_once('#').filter(|(doc, id)| !doc.trim().is_empty() && !id.is_empty()) else { continue };
        if doc.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("data:")) {
            continue;
        }
        let (text, loading) = fetched_svg(host, doc);
        pending |= loading;
        let Some(text) = text else { continue };
        out.push_str(&source[last..open]);
        out.push_str(&format!("data:image/svg+xml,{}#{id}", crate::tree_build::build_images::percent_encode(&text)));
        last = close;
        changed = true;
    }
    if !changed && !pending {
        return None;
    }
    out.push_str(&source[last..]);
    Some((out, pending))
}

/// The markup of an arrived SVG document at `value` (relative to the page), with whether it
/// is still loading.
fn fetched_svg(host: &mut WebHost, value: &str) -> (Option<String>, bool) {
    let Ok(url) = Url::parse_with_base(&value.replace("&amp;", "&"), &host.page.base) else { return (None, false) };
    let idx = host.request_image(url);
    match host.page.pictures.states.get(idx) {
        Some(ImageState::Svg { .. }) => (host.page.pictures.svg_text.get(&idx).cloned(), false),
        Some(ImageState::Pending) => (None, true),
        _ => (None, false),
    }
}

/// `source` with each `url()` of a `mask-image` / `mask` declaration that names a whole SVG
/// document (no fragment) replaced, once it has arrived, by that document as a `data:` URL.
fn rewrite_masks(host: &mut WebHost, source: &str) -> Option<(String, bool)> {
    if !source.to_ascii_lowercase().contains("mask") {
        return None;
    }
    let (mut out, mut last, mut pending, mut changed) = (String::with_capacity(source.len()), 0, false, false);
    for (open, close, value) in property_urls(source, "mask") {
        if value.is_empty() || value.contains('#') || value.to_ascii_lowercase().starts_with("data:") {
            continue;
        }
        let (text, loading) = fetched_svg(host, &value);
        pending |= loading;
        let Some(text) = text else { continue };
        out.push_str(&source[last..open]);
        out.push_str("data:image/svg+xml,");
        out.push_str(&crate::tree_build::build_images::percent_encode(&text));
        last = close;
        changed = true;
    }
    if !changed && !pending {
        return None;
    }
    out.push_str(&source[last..]);
    Some((out, pending))
}

/// The `<clipPath id="id">` element of SVG markup `text`, with its id renamed to `new_id`.
fn clip_path_markup(text: &str, id: &str, new_id: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let mut at = 0;
    while let Some(start) = lower[at..].find("<clippath").map(|i| i + at) {
        let open_end = lower[start..].find('>').map(|i| i + start)?;
        at = open_end;
        let tag = &text[start..open_end];
        let Some(attr) = [format!("id=\"{id}\""), format!("id='{id}'")].into_iter().find(|a| tag.contains(a.as_str())) else { continue };
        let renamed = tag.replacen(&attr, &format!("id=\"{new_id}\""), 1);
        if tag.ends_with('/') {
            return Some(format!("{renamed}>"));
        }
        let close = lower[open_end..].find("</clippath>").map(|i| i + open_end + "</clippath>".len())?;
        return Some(format!("{renamed}{}", &text[open_end..close]));
    }
    None
}

/// `source` with each `clip-path: url(doc.svg#c)` that names a `<clipPath>` of another SVG
/// document (fetched, or a `data:` URL) pointed at a copy of that element, appended to the
/// source under a fresh id (CSS Masking 1 §8.2: a clipping path may live in another document).
fn rewrite_clips(host: &mut WebHost, source: &str) -> Option<(String, bool)> {
    if !source.to_ascii_lowercase().contains("clip-path") {
        return None;
    }
    let (mut out, mut last, mut pending, mut defs) = (String::with_capacity(source.len()), 0, false, String::new());
    for (n, (open, close, value)) in property_urls(source, "clip-path").into_iter().enumerate() {
        let Some((doc, id)) = value.rsplit_once('#').filter(|(doc, id)| !doc.trim().is_empty() && !id.is_empty()) else { continue };
        let text = if doc.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("data:")) {
            makepad_svg::filter::decode_data_svg_url(doc).map(|(svg, _)| svg)
        } else {
            let (text, loading) = fetched_svg(host, doc);
            pending |= loading;
            text
        };
        let new_id = format!("__makepad_ext_clip_{n}");
        let Some(markup) = text.as_deref().and_then(|t| clip_path_markup(t, id, &new_id)) else { continue };
        defs.push_str(&markup);
        out.push_str(&source[last..open]);
        out.push('#');
        out.push_str(&new_id);
        last = close;
    }
    if defs.is_empty() && !pending {
        return None;
    }
    out.push_str(&source[last..]);
    if !defs.is_empty() {
        let at = out.to_ascii_lowercase().rfind("</svg>").unwrap_or(out.len());
        out.insert_str(at, &format!("<defs>{defs}</defs>"));
    }
    Some((out, pending))
}

/// `source` with each URL `<feImage>` href whose picture has arrived replaced by its handle;
/// `None` when it has none. The flag tells whether any is still loading.
fn rewrite_fe_images(host: &mut WebHost, source: &str) -> Option<(String, bool)> {
    let lower = source.to_ascii_lowercase();
    if !lower.contains("<feimage") {
        return None;
    }
    let (mut out, mut last, mut pending, mut changed) = (String::with_capacity(source.len()), 0, false, false);
    let mut at = 0;
    while let Some(start) = lower[at..].find("<feimage").map(|i| i + at) {
        let end = lower[start..].find('>').map_or(lower.len(), |i| i + start);
        let tag = &lower[start..end];
        at = end;
        let Some(h) = tag.find("href=").map(|i| start + i + 5) else { continue };
        let Some(quote) = source[h..].chars().next().filter(|c| *c == '"' || *c == '\'') else { continue };
        let Some(close) = source[h + 1..].find(quote).map(|i| h + 1 + i) else { continue };
        let raw = &source[h + 1..close];
        let value = raw.trim();
        if value.starts_with('#') || value.starts_with(IMAGE_HANDLE_HREF) || value.to_ascii_lowercase().starts_with("data:image/svg") {
            continue;
        }
        let Ok(url) = Url::parse_with_base(&value.replace("&amp;", "&"), &host.page.base) else { continue };
        let idx = host.request_image(url);
        match host.page.pictures.states.get(idx) {
            Some(ImageState::Raster { handle, .. }) => {
                out.push_str(&source[last..h + 1]);
                out.push_str(&format!("{IMAGE_HANDLE_HREF}{}", handle.0));
                last = close;
                changed = true;
            }
            Some(ImageState::Pending) => pending = true,
            _ => {}
        }
    }
    if !changed && !pending {
        return None;
    }
    out.push_str(&source[last..]);
    Some((out, pending))
}

/// Rewrites the `<feImage>` hrefs of the SVG sources published since `events_out[from]`.
pub(crate) fn publish_fe_images(host: &mut WebHost, from: usize) {
    for i in from..host.events_out.len() {
        let RuntimeEvent::Resource(ResourceOp::PutSvg { handle, source }) = &host.events_out[i] else { continue };
        let (handle, original) = (*handle, source.clone());
        host.page.fe_image_pending.remove(&handle);
        let Some((rewritten, pending)) = rewrite(host, &original) else { continue };
        if pending {
            host.page.fe_image_pending.insert(handle, original);
        }
        if let RuntimeEvent::Resource(ResourceOp::PutSvg { source, .. }) = &mut host.events_out[i] {
            *source = rewritten;
        }
    }
}

/// Publishes again the SVG sources whose `<feImage>` pictures were loading, now that one
/// arrived.
pub(crate) fn refresh_fe_images(host: &mut WebHost) {
    if host.page.fe_image_pending.is_empty() {
        return;
    }
    let waiting: Vec<_> = host.page.fe_image_pending.drain().collect();
    for (handle, original) in waiting {
        let Some((source, pending)) = rewrite(host, &original) else { continue };
        if pending {
            host.page.fe_image_pending.insert(handle, original);
        }
        host.events_out.push(RuntimeEvent::Resource(ResourceOp::PutSvg { handle, source }));
        host.dirty.paint = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_build::build_images::{percent_encode, svg_has_element};

    /// The pure parts of inlining another document's resources: finding the `url()`s of a
    /// property in serialized SVG, copying a `<clipPath>` under a fresh id, and a `data:` URL
    /// that decodes back to the document.
    #[test]
    fn external_svg_references_inline_masks_clips_and_filters() {
        let source = r#"<svg><style>.a{mask-image:url(m.svg);fill:red}</style><rect clip-path="url(&quot;c.svg#k&quot;)" filter="url(data:image/svg+xml;base64,AAAA#f)"/></svg>"#;
        let values = |prop| property_urls(source, prop).into_iter().map(|(_, _, v)| v).collect::<Vec<_>>();
        assert_eq!(values("mask"), vec!["m.svg"], "a mask-image declaration in a style sheet");
        assert_eq!(values("clip-path"), vec!["c.svg#k"], "a presentation attribute, its &quot; quotes dropped");
        assert_eq!(values("filter"), vec!["data:image/svg+xml;base64,AAAA#f"], "a data: URL keeps its `;`");
        let (open, close, _) = property_urls(source, "mask")[0];
        assert_eq!(&source[open..close], "m.svg", "the range covers the URL alone");

        let doc = r#"<svg><clipPath id="other"/><clipPath id="k" clipPathUnits="objectBoundingBox"><circle r=".5"/></clipPath></svg>"#;
        assert_eq!(clip_path_markup(doc, "k", "fresh").as_deref(),
            Some(r#"<clipPath id="fresh" clipPathUnits="objectBoundingBox"><circle r=".5"/></clipPath>"#),
            "the named clipPath is copied whole, under the fresh id, past one that does not match");
        assert_eq!(clip_path_markup(doc, "missing", "fresh"), None);
        assert!(svg_has_element(doc, "clippath", "k") && !svg_has_element(doc, "mask", "k"));

        let markup = "<svg xmlns=\"http://www.w3.org/2000/svg\"><mask id='m'/></svg> #(;)";
        let url = format!("data:image/svg+xml,{}", percent_encode(markup));
        assert!(!url[5..].contains(['#', '(', ')', '"', '\'', '<', ' ']), "nothing that ends a url() or an attribute: {url}");
        assert_eq!(makepad_svg::filter::decode_data_svg_url(&url).map(|(svg, _)| svg).as_deref(), Some(markup), "it decodes back");
    }
}
