#![forbid(unsafe_code)]
//! `<link rel=stylesheet|preload>` and `<style>` registration plus stylesheet/image arrivals.
use super::*;
use crate::fetch_worker::ResourceFetchOverride;
use makepad_web_css::{parse_media_query_list, tokenize};

pub(crate) fn sheet_media_matches(h: &WebHost, n: NodeId) -> bool {
    h.page.dom.get_attr(n, "media").filter(|m| !m.trim().is_empty())
        .is_none_or(|m| parse_media_query_list(&tokenize(m)).matches(&h.media_ctx()))
}

pub(crate) fn register_link_preload_image(h: &mut WebHost, n: NodeId, url: Url) {
    let key = url.to_string();
    if h.media.notified.get(&n).is_some_and(|prev| prev == &key) {
        return;
    }
    h.media.notified.insert(n, key);
    let cors = crate::session_ext::CorsSetting::from_attr(h.page.dom.get_attr(n, "crossorigin"));
    let idx = h.request_image_for(h.owner_document(n), url, cors);
    match h.page.pictures.states.get(idx).copied() {
        Some(ImageState::Pending) => {
            let list = h.media.link_waiters.entry(idx).or_default();
            if !list.contains(&n) { list.push(n); }
        }
        Some(ImageState::Raster { .. } | ImageState::Svg { .. }) => {
            h.media.pending_events.push_back((n, "load"));
        }
        Some(ImageState::Failed) => {
            h.media.pending_events.push_back((n, "error"));
        }
        None => {}
    }
}

pub(crate) fn register_link_stylesheet(h: &mut WebHost, n: NodeId, url: &Url) {
    // Reconciliation revisits every sheet. Only its first registration records parser ownership.
    if h.page.parser_sheet_turn && !h.media.notified.contains_key(&n) && sheet_media_matches(h, n) {
        h.page.parser_sheets.insert(n);
    }
    let request = h.page.dom.element_data(n).and_then(ResourceFetchOverride::for_link);
    let key = crate::page::sheet_key(url, request.as_ref());
    if h.media.notified.get(&n).is_some_and(|prev| prev == &key) {
        return;
    }
    if h.media.notified.insert(n, key.clone()).is_some() { h.page.sheets_changed = true; }
    h.media.linked_sheets.remove(&n);
    if let Some(cached) = h.page.sheet_cache.get(&key).filter(|_| !matches!(url.scheme(), "http" | "https")) {
        h.media.linked_sheets.insert(n, cached.clone());
        h.media.pending_events.push_back((n, "load"));
    } else {
        // A newly inserted link shares an in-flight load, but an earlier link's
        // completed response must go through HTTP freshness and revalidation.
        if h.page.sheet_cache.contains_key(&key) && !h.media.sheet_waiters.contains_key(&key) {
            h.page.requested_css.remove(&key);
        }
        let list = h.media.sheet_waiters.entry(key).or_default();
        if !list.contains(&n) { list.push(n); }
    }
}

pub(crate) fn register_style_element(h: &mut WebHost, n: NodeId, css: std::sync::Arc<str>, sheet: &makepad_web_css::Stylesheet) {
    // Reconciliation revisits every sheet. Only its first registration records parser ownership.
    if h.page.parser_sheet_turn && !h.media.style_notified.contains_key(&n) && sheet_media_matches(h, n) {
        h.page.parser_sheets.insert(n);
    }
    if h.media.style_notified.get(&n).is_some_and(|prev| prev == &css) {
        return;
    }
    h.media.style_notified.insert(n, css);
    let mut pending = HashSet::new();
    for import in sheet.imports() {
        if let Ok(url) = Url::parse_with_base(&import.url, &h.page.base) {
            let fetch = import.request.as_ref().map(|spec| ResourceFetchOverride::from_spec(Some(spec), None));
            let key = crate::page::sheet_key(&url, fetch.as_ref());
            if !h.page.sheet_cache.contains_key(&key) {
                pending.insert(key);
            }
        }
    }
    if pending.is_empty() {
        h.media.style_waiters.remove(&n);
        h.media.pending_events.push_back((n, "load"));
    } else {
        h.media.style_waiters.insert(n, (pending, false));
    }
}

// ----- PageSession resource arrival & queued media events -----

impl PageSession {
    pub(crate) fn explicitly_blocking_sheet_pending(&self) -> bool {
        let h = &self.host;
        let blocks = |&n: &NodeId| h.requests_render_block(n) && h.page.dom.is_connected(h.page.doc, n)
            && !h.sheet_off(n) && sheet_media_matches(h, n);
        h.media.style_waiters.keys().any(blocks) || h.media.sheet_waiters.iter().any(|(key, nodes)| {
            nodes.iter().any(|n| h.media.notified.get(n) == Some(key) && blocks(n))
        })
    }

    /// Whether this document has a parser-created style sheet blocking scripts.
    pub(crate) fn script_blocking_sheet_pending(&mut self) -> bool {
        if self.pending_stylesheets == 0 {
            self.host.page.parser_sheets.clear();
            return false;
        }
        let mut sheets = std::mem::take(&mut self.host.page.parser_sheets);
        let h = &self.host;
        sheets.retain(|&n| {
            h.is_in_active_doc(n) && h.owner_document(n) == h.page.doc
                && (h.media.style_waiters.contains_key(&n) || h.media.notified.get(&n)
                    .and_then(|url| h.media.sheet_waiters.get(url)).is_some_and(|nodes| nodes.contains(&n)))
                && sheet_media_matches(h, n)
        });
        self.host.page.parser_sheets = sheets;
        !self.host.page.parser_sheets.is_empty()
    }

    /// The encoding a sheet without its own is read in (CSS Syntax 3 §3.2): its `<link charset>`
    /// when that names an encoding, else the document's.
    fn sheet_environment_encoding(&self, slot: usize) -> &'static str {
        let dom = &self.host.page.dom;
        self.host.page.sheets.slots.get(slot).and_then(|s| s.origin)
            .and_then(|owner| dom.element_data(owner)?.attr("charset"))
            .and_then(charset::from_label)
            .map_or(self.host.page.charset_name, |c| c.name())
    }

    pub(crate) fn stylesheet_arrived(&mut self, slot: usize, requested_url: Url, result: Result<DecodedPayload, String>, events: &mut Events) {
        self.outstanding = self.outstanding.saturating_sub(1);
        self.pending_stylesheets = self.pending_stylesheets.saturating_sub(1);
        let url_key = requested_url.to_string();
        // The load caches under the key its request was made with; the next load of the
        // URL with other request modifiers starts now.
        let cache_key = self.host.finish_sheet_load(&url_key);
        let ok = match result {
            Ok(DecodedPayload::Bytes { content_type, final_url, same_origin_chain, .. })
                if !self.accepts_sheet_type(content_type.as_deref(), &final_url, same_origin_chain) =>
            {
                console(events, format!("{requested_url}: stylesheet MIME type {:?} is not text/css", content_type.unwrap_or_default()));
                false
            }
            Ok(DecodedPayload::Bytes { bytes, content_type, final_url, .. }) => {
                let environment = self.sheet_environment_encoding(slot);
                let css = charset::decode_css_with_fallback(&bytes, content_type.as_deref(), Some(environment));
                self.stats.stylesheets_loaded += 1;
                self.host.page.cache_stylesheet(cache_key.clone(), css, final_url);
                true
            }
            Err(err) => {
                console(events, format!("{requested_url}: {err}"));
                false
            }
            Ok(_) => false,
        };
        self.host.release_loaded_slots();
        // A `<link>` waits for its own request: a modified `@import` of its URL is another one.
        let mut waiters = Vec::new();
        for n in self.host.media.sheet_waiters.remove(&cache_key).unwrap_or_default() {
            if self.host.media.notified.get(&n) != Some(&cache_key) { continue; }
            if ok { self.host.media.linked_sheets.insert(n, self.host.page.sheet_cache[&cache_key].clone()); }
            waiters.push((n, ok));
        }
        // A `<style>` fires `error` when any of its imports failed, whichever finished last.
        for (&snode, (pending, failed)) in &mut self.host.media.style_waiters {
            if pending.remove(&cache_key) {
                *failed |= !ok;
                if pending.is_empty() { waiters.push((snode, !*failed)); }
            }
        }
        for &(node, _) in &waiters { self.host.media.style_waiters.remove(&node); }
        let doc = self.document;
        for (node, ok) in waiters {
            if self.document != doc { break; }
            if self.host.page.dom.node(node).is_some() {
                self.fire(Some(node), if ok { "load" } else { "error" }, "Event", false, false, Default::default(), events);
            }
        }
        if self.document == doc && self.host.page.style_blocked.is_some() && !self.script_blocking_sheet_pending() {
            self.resume_style_blocked(events);
        }
    }

    /// Whether a fetched stylesheet's Content-Type lets it apply (HTML §4.2.4 "fetch and
    /// process the linked resource", CSS Cascade 5 §2.2): `text/css`, or anything in a quirks
    /// mode document when the response is CORS-same-origin (no redirect left the origin). A
    /// response with no type passes only from the page's own origin or a non-network scheme
    /// (local files and generated responses carry none); a cross-origin one is not `text/css`.
    fn accepts_sheet_type(&self, content_type: Option<&str>, final_url: &Url, same_origin_chain: bool) -> bool {
        let page = &self.host.page;
        let same_origin = same_origin_chain && page.origin.same_origin(&final_url.origin());
        let Some(ct) = content_type else {
            return same_origin || !matches!(final_url.scheme(), "http" | "https");
        };
        if ct.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("text/css") {
            return true;
        }
        page.dom.quirks_mode(page.doc) == makepad_web_dom::QuirksMode::Quirks && same_origin
    }

    pub(crate) fn image_arrived(&mut self, key: u64, requested_url: Url, result: Result<DecodedPayload, String>, events: &mut Events) {
        self.outstanding = self.outstanding.saturating_sub(1);
        let idx = key as usize;
        let state = match result {
            Ok(payload) => {
                let (state, op) = decoded_picture_state(&mut self.host, idx, payload);
                if let Some(op) = op {
                    events.push(RuntimeEvent::Resource(op));
                    self.stats.images_loaded += 1;
                }
                state
            }
            Err(err) => {
                console(events, format!("{requested_url}: {err}"));
                ImageState::Failed
            }
        };
        if let Some(slot) = self.host.page.pictures.states.get_mut(idx) {
            *slot = state;
            crate::media_js::relayout_picture_users(&mut self.host, idx);
        }
        self.host.upload_unoriented_pictures();
        crate::page::fe_image::refresh_fe_images(&mut self.host);
        crate::svg_embed::use_document_arrived(&mut self.host, idx);
        let ok = !matches!(state, ImageState::Failed);
        let decode_waiters = self.host.media.decode_waiters.remove(&idx).unwrap_or_default();
        if !decode_waiters.is_empty() {
            self.settle_decode_waiters(decode_waiters, ok, events);
        }
        let mut waiters = self.host.media.img_waiters.remove(&idx).unwrap_or_default();
        waiters.retain(|n| self.host.media.node_image.get(n) == Some(&idx));
        if let Some(links) = self.host.media.link_waiters.remove(&idx) {
            waiters.extend(links);
        }
        let event_name = if ok { "load" } else { "error" };
        let doc = self.document;
        for node in waiters {
            if self.document != doc { break; }
            if self.host.page.dom.node(node).is_some() {
                self.fire_node(node, event_name, "Event", false, false, Default::default(), events);
            }
        }
        if self.document == doc {
            crate::frames_nav::frame_image_arrived(self, idx, events);
        }
    }

    pub(super) fn settle_decode_waiters(&mut self, caps: Vec<Capability>, ok: bool, events: &mut Events) {
        if !self.run_js_task(events, |cx| {
            for cap in &caps { cap.root(cx); }
            for cap in caps {
                let val = if ok {
                    Ok(JsValue::UNDEFINED)
                } else {
                    with_host(cx, |vm, h| Err(h.dom_exception(vm, "EncodingError", "Image failed to decode")))
                };
                cap.settle(cx, val)?;
            }
            Ok(())
        }) { return; }
        self.after_turn(events);
    }

    pub(crate) fn drain_media_events(&mut self, events: &mut Events) {
        let count = self.host.media.pending_events.len();
        let doc = self.document;
        for _ in 0..count {
            if self.document != doc || self.pending.is_some() { break; }
            let Some((node, kind)) = self.host.media.pending_events.pop_front() else { break };
            if kind == crate::content_visibility::STATE_CHANGE {
                let Some(skipped) = self.host.take_contents_news(node) else { continue };
                let init = crate::events_extra::EventInit { flags: &[("skipped", skipped)], ..Default::default() };
                self.fire_node(node, kind, "ContentVisibilityAutoStateChangeEvent", true, true, init, events);
            } else if self.host.page.dom.node(node).is_some() {
                self.fire_node(node, kind, "Event", false, false, Default::default(), events);
            }
        }
    }
}

#[cfg(test)]
#[path = "c3_runtime_tests.rs"]
mod c3_tests;

#[cfg(test)]
#[path = "c3p2_runtime_tests.rs"]
mod c3p2_tests;
