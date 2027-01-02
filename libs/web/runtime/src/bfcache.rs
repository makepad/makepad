#![forbid(unsafe_code)]
//! A frozen document owns its VM and native roots together. Only the active
//! document participates in the site's timer and animation scheduling.
//!
//! Two tiers keep a page for Back and Forward. Within a site, the session keeps the frozen
//! realm here while the renderer's resources are cleared for the next document, and a restore
//! uploads the fonts and pictures again from what the realm kept (`replay_resources`). Across
//! sites, the browser parks the whole placement (`SiteCommand::FreezeTab`): the site thread keeps
//! the realm frozen in place and the browser keeps its resources, so nothing is uploaded again.
use crate::{js_host::WebHost, session::{Events, PageSession}, tree_build::ImageState, PageStats, ResourceOp, RuntimeEvent};
use makepad_js::JsRuntime;
use std::collections::VecDeque;
use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemoryPressureLevel { Moderate, Critical }

const MAX_ENTRIES: usize = 4;
const DEFAULT_BUDGET: usize = 64 << 20;
/// The compressed picture sources a document keeps for a restore. A document whose pictures do
/// not all fit (nor are kept as pixels) is not cached: a restored page never shows a blank picture.
pub(crate) const RETAINED_ENCODED_BYTES: usize = 16 << 20;

pub struct CacheBudget {
    used: AtomicUsize,
    limit: usize,
    broker: Option<Arc<dyn crate::RendererBrokerChannel>>,
}

impl Default for CacheBudget {
    fn default() -> Self { Self::new(DEFAULT_BUDGET) }
}

impl CacheBudget {
    /// The documents kept by all the sites that share it hold at most `limit` bytes, and never
    /// more than the 64 MiB of the default.
    pub fn new(limit: usize) -> Self {
        Self { used: AtomicUsize::new(0), limit: limit.min(DEFAULT_BUDGET), broker: None }
    }

    pub(crate) fn remote(broker: Arc<dyn crate::RendererBrokerChannel>) -> Self {
        Self { broker: Some(broker), ..Self::default() }
    }

    pub(crate) fn reserve(&self, bytes: usize) -> bool {
        if let Some(broker) = &self.broker { return broker.cache_reserve(bytes); }
        self.used.try_update(Ordering::AcqRel, Ordering::Acquire,
            |n| n.checked_add(bytes).filter(|&next| next <= self.limit)).is_ok()
    }

    pub(crate) fn release(&self, bytes: usize) {
        if let Some(broker) = &self.broker { return broker.cache_release(bytes); }
        self.used.fetch_sub(bytes, Ordering::AcqRel);
    }
}

struct Reservation(Arc<CacheBudget>, usize);

impl Drop for Reservation {
    fn drop(&mut self) { self.0.release(self.1); }
}

pub(crate) struct Frozen {
    pub document: u64,
    pub host: WebHost,
    pub js: Option<JsRuntime>,
    pub stats: PageStats,
    pub title: String,
    pub frozen_ms: f64,
}

#[derive(Default)]
pub(crate) struct BfCache {
    entries: VecDeque<(Reservation, Box<Frozen>)>,
    pub budget: Arc<CacheBudget>,
    limit: Option<usize>,
    pub no_store: bool,
    pub next_no_store: bool,
    /// The document could be kept here when its navigation began.
    pub candidate: bool,
    /// The document could be kept in place, on its site's thread, when its navigation began.
    pub in_place: bool,
    /// When the document was frozen in place (`PageSession::freeze_in_place`), by its clock.
    pub frozen_at: Option<f64>,
}

impl BfCache {
    pub fn take(&mut self, document: u64) -> Option<Box<Frozen>> {
        let i = self.entries.iter().position(|(_, f)| f.document == document)?;
        self.entries.remove(i).map(|(_, f)| f)
    }

    pub fn prune(&mut self, history: &crate::History) {
        self.entries.retain(|(_, f)| (0..history.len()).any(|i| history.get(i).is_some_and(|e| e.document == f.document)));
    }

    pub fn insert(&mut self, frozen: Box<Frozen>) {
        let bytes = std::mem::size_of::<Frozen>().saturating_add(frozen_bytes(&frozen.host, frozen.js.as_ref(), &frozen.stats));
        let limit = self.limit.unwrap_or(DEFAULT_BUDGET);
        if bytes > limit { return; }
        let mut held = self.entries.iter().map(|(r, _)| r.1).sum::<usize>();
        while self.entries.len() >= MAX_ENTRIES || held > limit - bytes {
            let Some((reservation, _)) = self.entries.pop_front() else { return };
            held -= reservation.1;
        }
        while !self.budget.reserve(bytes) {
            if self.entries.pop_front().is_none() { return; }
        }
        self.entries.push_back((Reservation(self.budget.clone(), bytes), frozen));
    }
}

/// What a frozen document holds: its script heap, tree, paint tree and display list, and the
/// font and picture bytes it keeps to upload again.
fn frozen_bytes(host: &WebHost, js: Option<&JsRuntime>, stats: &PageStats) -> usize {
    js.map_or(0, |js| js.heap_stats().allocated_bytes)
        .saturating_add(host.page.raw_document_html.as_ref().map_or(0, |s| s.len()))
        .saturating_add(host.page.dom.slot_count().saturating_mul(std::mem::size_of::<makepad_web_dom::Node>()))
        .saturating_add(std::mem::size_of_val(host.paint_tree.nodes.as_slice()))
        .saturating_add(stats.display_items.saturating_mul(std::mem::size_of::<makepad_web_types::DisplayItem>()))
        .saturating_add(host.retained_resource_bytes())
}

impl WebHost {
    /// The bytes this document keeps of its fonts and pictures: compressed sources, pixels kept
    /// for `drawImage()`, font files and SVG markup.
    pub(crate) fn retained_resource_bytes(&self) -> usize {
        let pictures = &self.page.pictures;
        self.media.encoded_bytes.saturating_add(self.media.cached_rgba_bytes)
            .saturating_add(self.fonts.retained_bytes())
            .saturating_add(pictures.svg_text.values().chain(self.page.svg_sources.values()).map(String::len).sum::<usize>())
    }

    /// Whether every resource the renderer holds for this document can be uploaded again after
    /// `ResourceOp::Clear`: raster pictures from their kept source or pixels, SVGs from their
    /// markup, fonts from their bytes. Canvases, videos, frames and paint worklet pictures cannot.
    pub(crate) fn can_replay_resources(&self) -> bool {
        let pictures = &self.page.pictures;
        self.frames.by_iframe.is_empty() && pictures.canvases.is_empty() && pictures.videos.is_empty()
            && !pictures.paint.holds_pictures()
            && pictures.states.iter().enumerate().all(|(idx, state)| match state {
                ImageState::Raster { .. } => self.media.encoded_images.contains_key(&idx) || pictures.raster_rgba.contains_key(&idx),
                ImageState::Svg { .. } => pictures.svg_text.contains_key(&idx),
                ImageState::Failed => true,
                ImageState::Pending => false,
            })
            && pictures.svgs.keys().all(|n| self.page.svg_sources.contains_key(n))
    }

    /// Uploads this document's fonts and pictures again under their own handles, after the
    /// `ResourceOp::Clear` of a restore. The bytes are shared, not copied, but for a picture kept
    /// only as pixels. Cost: one op per face and picture.
    pub(crate) fn replay_resources(&mut self, events: &mut Events) {
        let from = self.events_out.len();
        self.fonts.replay_resources(&mut self.events_out);
        let pictures = &self.page.pictures;
        for (idx, state) in pictures.states.iter().enumerate() {
            let op = match *state {
                ImageState::Raster { handle, .. } => match (self.media.encoded_images.get(&idx), pictures.raster_rgba.get(&idx)) {
                    (Some((width, height, encoded)), pixels) => ResourceOp::PutImageEncoded {
                        handle, width: *width, height: *height,
                        rgba: pixels.filter(|(w, h, _)| (w, h) == (width, height)).map(|(_, _, px)| px.clone()),
                        encoded: encoded.clone(), max_dim: *width.max(height),
                    },
                    (None, Some((width, height, px))) => ResourceOp::PutImageRgba { handle, width: *width, height: *height, rgba: px.to_vec() },
                    (None, None) => continue,
                },
                ImageState::Svg { handle, .. } => match pictures.svg_text.get(&idx) {
                    Some(source) => ResourceOp::PutSvg { handle, source: source.clone() },
                    None => continue,
                },
                ImageState::Pending | ImageState::Failed => continue,
            };
            self.events_out.push(RuntimeEvent::Resource(op));
        }
        let mut inline: Vec<_> = pictures.svgs.iter()
            .filter_map(|(n, (handle, _))| Some((*handle, self.page.svg_sources.get(n)?.clone()))).collect();
        inline.sort_unstable_by_key(|(handle, _)| handle.0);
        self.events_out.extend(inline.into_iter().map(|(handle, source)| RuntimeEvent::Resource(ResourceOp::PutSvg { handle, source })));
        crate::page::fe_image::publish_fe_images(self, from);
        // Unturned copies are made again from the kept pixels, under new handles.
        self.page.pictures.unoriented.clear();
        self.upload_unoriented_pictures();
        events.extend(self.events_out.drain(from..));
    }
}

impl PageSession {
    pub fn bfcache_bytes(&self) -> usize {
        self.bfcache.entries.iter().map(|(entry, _)| entry.1).sum()
    }

    pub fn bfcache_entries(&self) -> usize { self.bfcache.entries.len() }

    /// About how many bytes the document holds while it is kept.
    pub(crate) fn kept_bytes(&self) -> usize { frozen_bytes(&self.host, self.js.as_ref(), &self.stats) }

    pub fn set_bfcache_budget(&mut self, bytes: usize) {
        self.bfcache.limit = Some(bytes);
        while self.bfcache_bytes() > bytes { self.bfcache.entries.pop_front(); }
    }

    /// Lets go of kept documents, the oldest first, then of the shown one's garbage.
    pub fn memory_pressure(&mut self, pressure: MemoryPressureLevel) {
        let count = self.bfcache.entries.len();
        let keep = if pressure == MemoryPressureLevel::Critical { 0 } else { count / 2 };
        self.bfcache.entries.drain(..count - keep);
        self.collect_garbage();
    }

    /// Whether the document can be kept within its site (`BfCache`): the renderer's resources
    /// are cleared for the next document, so only a document that can upload them all again is.
    pub(crate) fn can_freeze(&self) -> bool {
        self.can_freeze_in_place() && self.host.can_replay_resources()
    }

    /// Whether the document can be kept frozen in place while another site's page is shown: it
    /// holds nothing that keeps talking to the network, other documents or devices, and no
    /// listener expects the document to be unloaded.
    pub(crate) fn can_freeze_in_place(&self) -> bool {
        let h = &self.host;
        #[cfg(feature = "rtc")]
        if !h.sub.rtc.peers.is_empty() || !h.sub.rtc.tracks.is_empty() || !h.sub.rtc.prompts.is_empty() { return false; }
        // A live legacy PerformanceNavigation object observes traversals.
        // Its type must agree with the navigation entry already published
        // in this realm. Retain the original timeline only as a whole.
        if !h.sub.wiz.perf.nav_objs.is_empty() { return false; }
        // Out-of-process frames belong to other site threads, which go on running.
        if h.frames.by_iframe.values().any(|f| f.remote.is_some()) { return false; }
        self.document != 0 && !self.bfcache.no_store && self.bfcache.limit != Some(0)
            && !self.config.embedded_document && self.outstanding == 0
            && h.pending_fetches.is_empty() && h.websockets.is_empty() && h.xhrs.inflight_count() == 0
            // An `EventSource` or a streamed answer still reads its response body.
            && !crate::streams_js::has_network_bodies(h) && !h.sub.webtransport.has_open()
            && !h.sub.wiz.bc.has_open() && !h.sub.workers.has_open() && !h.sub.idb.requests.has_pending_work()
            // Media elements and running audio contexts keep their players and devices.
            && h.media_playback.players.is_empty() && h.media_playback.pending_fetches.is_empty() && !self.web_audio_running()
            && h.events.window_listener_ids(None, "unload").is_empty()
            // A page guarding unsaved work is never left without the prompt it asks for.
            && h.events.window_listener_ids(None, "beforeunload").is_empty()
    }

    pub(crate) fn transition(&mut self, kind: &str, events: &mut Events) {
        if kind == "pageshow" { self.host.sub.wiz.perf.restored(); }
        let init = crate::events_extra::EventInit { flags: &[("persisted", true)], ..Default::default() };
        self.fire(None, kind, "PageTransitionEvent", false, false, init, events);
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn sites_share_one_limit_and_give_back_what_they_held() {
        let budget = Arc::new(CacheBudget::new(100));
        let held = budget.reserve(60).then(|| Reservation(budget.clone(), 60));
        assert!(held.is_some() && !budget.reserve(50) && budget.reserve(40));
        drop(held);
        assert!(budget.reserve(60) && !budget.reserve(1));
        assert_eq!((CacheBudget::new(usize::MAX).limit, CacheBudget::default().limit), (DEFAULT_BUDGET, DEFAULT_BUDGET));
    }
}
