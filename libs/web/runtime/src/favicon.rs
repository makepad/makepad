#![forbid(unsafe_code)]
//! The shown document's site icon (HTML §4.6.7.8, link type `icon`): its `<link rel="icon">`
//! candidates ranked toward the size a tab shows, then the origin's `/favicon.ico`, tried in
//! turn until one decodes. Icon loads are the browser's own: they never count as the page's
//! subresources, so a slow or missing icon holds neither `load` nor the loading state, and the
//! navigation's id cancels them with the document.

use crate::fetch_worker::{decode_data_picture, DecodedPayload, FetchId, FetchJob, ResourceKind};
use crate::scripts::ReadyState;
use crate::session::{console, Events};
use crate::{FaviconImage, PageSession, RuntimeEvent};
use makepad_web_dom::ElementData;
use makepad_web_net::{CredentialsMode, RedirectMode, RequestMode, Url};
use std::collections::VecDeque;

/// Marks an image load's key as an icon load: picture keys are indices, far below it.
pub(crate) const FAVICON_KEY_BIT: u64 = 1u64 << 63;
const MAX_FAVICON_CANDIDATES: usize = 4;
/// The side a tab shows its icon at (16 CSS px at 2x): the declared size closest to it wins.
const TARGET_SIZE: u32 = 32;

#[derive(Default)]
pub(crate) struct FaviconState {
    /// Signature of `<link rel="icon">` URLs last discovered for this document.
    discovered_key: Vec<String>,
    /// Remaining fallback candidate URLs to try if the current fetch fails.
    queue: VecDeque<Url>,
    /// Active fetch key (`FAVICON_KEY_BIT | seq`), if any.
    in_flight: Option<u64>,
    /// Monotonic sequence counter for favicon keys.
    seq: u64,
    /// Whether a favicon has already been resolved for the current `discovered_key`.
    resolved: bool,
    /// Whether `FaviconChanged(Some(_))` is currently displayed on the tab for this document.
    emitted: bool,
    /// Cached DOM generation (`Option<u64>`, reset to `None` in `reset_favicon`) so initial `dom.generation() == 0` is never skipped.
    last_dom_gen: Option<u64>,
}

/// How well an icon link fits the tab, lower first: exactly [`TARGET_SIZE`], then the smallest
/// larger size, then `sizes="any"` or SVG, then no size given, then the largest smaller size.
fn link_rank(link: &ElementData, url: &Url) -> (u8, u32) {
    let svg = link.attr("type").is_some_and(|t| t.trim().eq_ignore_ascii_case("image/svg+xml"))
        || if url.scheme() == "data" {
            url.as_str().get(5..18).is_some_and(|mime| mime.eq_ignore_ascii_case("image/svg+xml"))
        } else {
            let path = url.path();
            path.get(path.len().saturating_sub(4)..).is_some_and(|ext| ext.eq_ignore_ascii_case(".svg"))
        };
    let mut parsed: Option<(u8, u32)> = None;
    for token in link.attr("sizes").unwrap_or("").split_ascii_whitespace() {
        let rank = if token.eq_ignore_ascii_case("any") {
            (2, 0)
        } else {
            let Some((w, h)) = token.split_once(['x', 'X']) else { continue };
            let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) else { continue };
            match w.max(h) {
                0 => continue,
                side if side == TARGET_SIZE => (0, 0),
                side if side > TARGET_SIZE => (1, side),
                side => (4, TARGET_SIZE - side),
            }
        };
        parsed = Some(parsed.map_or(rank, |best| best.min(rank)));
    }
    match (parsed, svg) {
        (Some(rank), true) => rank.min((2, 0)),
        (Some(rank), false) => rank,
        (None, true) => (2, 0),
        (None, false) => (3, 0),
    }
}

impl PageSession {
    /// Ordered favicon candidate URLs per HTML §4.6.7.8 (`<link rel="icon">` / `shortcut icon`,
    /// ranked closest to 32px raster / SVG, followed by `/favicon.ico` for `http`/`https`).
    pub fn favicon_candidates(&self) -> Vec<String> {
        self.favicon_urls().iter().map(Url::to_string).collect()
    }

    fn favicon_urls(&self) -> Vec<Url> {
        let page = &self.host.page;
        let dom = &page.dom;
        let allow_file = page.is_file && self.config.allow_file_urls;
        let allowed = |url: &Url| match url.scheme() {
            "http" | "https" | "data" => true,
            "file" => allow_file,
            _ => false,
        };
        let mut links: Vec<((u8, u32), usize, Url)> = Vec::new();
        for (order, node) in dom.descendants(page.doc).enumerate() {
            let Some(link) = dom.element_data(node).filter(|e| e.is_html("link")) else { continue };
            if !link.attr("rel").is_some_and(|rel| rel.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("icon"))) {
                continue;
            }
            let href = link.attr("href").map(str::trim).filter(|href| !href.is_empty());
            let Some(url) = href.and_then(|href| Url::parse_with_base(href, &page.base).ok()).filter(allowed) else {
                continue;
            };
            links.push((link_rank(link, &url), order, url));
        }
        // Of icons that fit alike, the last one declared wins (§4.6.7.8).
        links.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        let mut urls: Vec<Url> = Vec::new();
        let fallback = matches!(page.url.scheme(), "http" | "https").then(|| Url::parse_with_base("/favicon.ico", &page.url).ok()).flatten();
        let declared_cap = if fallback.is_some() { MAX_FAVICON_CANDIDATES - 1 } else { MAX_FAVICON_CANDIDATES };
        for url in links.into_iter().map(|(.., url)| url) {
            if urls.len() < declared_cap && !urls.iter().any(|u| u.as_str() == url.as_str()) {
                urls.push(url);
            }
        }
        if let Some(url) = fallback {
            if urls.len() < MAX_FAVICON_CANDIDATES && !urls.iter().any(|u| u.as_str() == url.as_str()) {
                urls.push(url);
            }
        }
        urls
    }

    /// A new document: its icon is not known yet, and none of the last one's loads counts.
    pub(crate) fn reset_favicon(&mut self, events: &mut Events) {
        if !self.config.fetch_favicons {
            return;
        }
        let seq = self.favicon.seq;
        self.favicon = FaviconState { seq, ..FaviconState::default() };
        events.push(RuntimeEvent::FaviconChanged(None));
    }

    /// Once the document is parsed, and again whenever its tree changed, looks at its icon
    /// links: a different list starts over from its best candidate.
    pub(crate) fn maybe_fetch_favicon(&mut self, events: &mut Events) {
        if !self.config.fetch_favicons || self.document == 0 || self.pending.is_some() || self.host.ready_state == ReadyState::Loading {
            return;
        }
        let generation = self.host.page.dom.generation();
        if self.favicon.last_dom_gen == Some(generation) {
            return;
        }
        self.favicon.last_dom_gen = Some(generation);
        let urls = self.favicon_urls();
        let key: Vec<String> = urls.iter().map(Url::to_string).collect();
        if key == self.favicon.discovered_key {
            return;
        }
        self.favicon.discovered_key = key;
        self.favicon.queue = urls.into();
        (self.favicon.in_flight, self.favicon.resolved) = (None, false);
        self.fetch_next_favicon(events);
    }

    /// Asks for the next candidate: a `data:` URL decodes at once, any other goes to the
    /// workers under the document's navigation id, outside the page's own load.
    fn fetch_next_favicon(&mut self, events: &mut Events) {
        while !self.favicon.resolved && self.favicon.in_flight.is_none() {
            let Some(url) = self.favicon.queue.pop_front() else {
                if self.favicon.emitted {
                    self.favicon.emitted = false;
                    events.push(RuntimeEvent::FaviconChanged(None));
                }
                return;
            };
            self.favicon.seq += 1;
            let key = FAVICON_KEY_BIT | self.favicon.seq;
            if let Some(result) = decode_data_picture(&url) {
                self.take_favicon(&url, result, events);
                continue;
            }
            let job = FetchJob {
                nav_id: self.nav_id, fetch_id: FetchId(self.handle()), kind: ResourceKind::Image { key }, url,
                origin: Some(self.host.page.origin.clone()), allow_file: self.host.page.is_file,
                method: "GET".to_string(), headers: vec![], body: vec![],
                mode: RequestMode::NoCors, credentials: CredentialsMode::Include, redirect: RedirectMode::Follow,
            };
            if self.worker.submit(job).is_ok() {
                self.favicon.in_flight = Some(key);
            }
        }
    }

    /// An icon load answered: the icon when it decoded, else the next candidate.
    pub(crate) fn favicon_arrived(&mut self, key: u64, url: Url, result: Result<DecodedPayload, String>, events: &mut Events) {
        if self.favicon.in_flight != Some(key) {
            return;
        }
        self.favicon.in_flight = None;
        if !self.take_favicon(&url, result, events) {
            self.fetch_next_favicon(events);
        }
    }

    /// Shows `result` as the icon when it is a picture; false (and why, on the console) when not.
    fn take_favicon(&mut self, url: &Url, result: Result<DecodedPayload, String>, events: &mut Events) -> bool {
        let image = match result {
            Ok(DecodedPayload::ImageRgba { width, height, rgba, .. }) => FaviconImage::Rgba { width, height, rgba },
            Ok(DecodedPayload::Svg { source, .. }) => FaviconImage::Svg { source },
            Ok(_) => {
                console(events, format!("{url}: not a picture"));
                return false;
            }
            Err(err) => {
                console(events, format!("{url}: {err}"));
                return false;
            }
        };
        self.favicon.resolved = true;
        self.favicon.emitted = true;
        self.favicon.queue.clear();
        events.push(RuntimeEvent::FaviconChanged(Some(image)));
        true
    }
}
