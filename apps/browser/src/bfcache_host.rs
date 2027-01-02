#![forbid(unsafe_code)]
//! Pages kept across sites for Back and Forward. A tab that leaves a page for another site's
//! parks its placement instead of closing it: the site thread keeps the page frozen in place
//! (`SiteCommand::FreezeTab`) and the tab keeps its resource store, compositor and last frame,
//! as a hidden tab does. Going back to the page swaps them in again (the frame shows on the next
//! beat) and thaws the page (`SiteCommand::ThawTab`), which goes on from where it stopped.
//!
//! Nothing waits for the site: the tab parks at once, and a page the site cannot keep is let go
//! when its `SiteEvent::FreezeOutcome` says so. At most `MAX_PARKED` placements of all tabs,
//! `MAX_PARKED_BYTES` together, are kept, fewer on a machine with little memory
//! ([`parked_limits`]), the oldest going first; a placement whose history entry is gone, whose
//! tab closes or whose site ends goes with it.
//!
//! Cost on the UI thread: parking and thawing are O(1) swaps plus one command; the bounds and
//! pruning walk at most `MAX_PARKED` placements.

use super::site_tab::ChromeState;
use super::{NativeBackend, Start, FALLBACK_VIEWPORT};
use crate::history_store::private_url;
use crate::tabs::TabId;
use makepad_web_renderer::{wt, CompositorState, SceneView, WebResourceStore, WebSurface};
use makepad_web_runtime::{CommittedFrame, MemoryPressureLevel, PageStats, SiteCommand, SiteKey, StorageGrant};
use makepad_web_runtime::embedded_navigation::FrameResponses;
use makepad_web_runtime::protocol_check::{ProtocolEvent, ResourceId};
use makepad_widgets::*;
use makepad_widgets::makepad_platform::hardware_budgets::{HardwareBudgets, MemoryPressure};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

/// Placements kept across all tabs.
pub(crate) const MAX_PARKED: usize = 4;
/// What they hold together: the site's estimate of each page's realm and the pictures the
/// browser keeps for it.
pub(crate) const MAX_PARKED_BYTES: usize = 96 << 20;

/// How many placements this machine keeps, and what they may hold together.
fn parked_limits(budgets: &HardwareBudgets) -> (usize, usize) {
    (budgets.retained_snapshot_count.min(MAX_PARKED), (budgets.retained_snapshot_bytes / 2 * 3).min(MAX_PARKED_BYTES))
}

/// How the browser divides the memory for what it can read or compile again.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CacheShares {
    /// Compiled scripts.
    pub scripts: usize,
    /// Bodies of responses that are on disk too.
    pub responses: usize,
    /// Pages of the profile's databases.
    pub pages: makepad_web_net::storage::paged::Config,
}

impl CacheShares {
    pub(crate) fn of(budgets: &HardwareBudgets) -> Self {
        let eighth = budgets.rebuildable_cache_bytes / 8;
        Self {
            scripts: 3 * eighth, responses: 2 * eighth,
            pages: makepad_web_net::storage::paged::Config { cache_bytes: 2 * eighth, tx_dirty_budget: eighth },
        }
    }
}

/// A tab's placement kept, frozen, while another site's page has the tab.
pub(crate) struct ParkedPlacement {
    pub tab_id: TabId,
    /// The history entry's document number, the page's `nav_epoch`.
    pub document: u64,
    pub site_key: SiteKey,
    pub wire_id: u64,
    storage_grant: Option<StorageGrant>,
    frame_responses: Option<Arc<FrameResponses>>,
    /// Its pictures and fonts, decoded pixels shed until shown again.
    resources: WebResourceStore,
    compositor: CompositorState,
    /// The list the surface drew, at `zoom`.
    display_list: Option<Rc<wt::DisplayList>>,
    latest_frame: Option<CommittedFrame>,
    scene: Option<SceneView>,
    chrome: ChromeState,
    cursor: wt::CursorKind,
    stats: PageStats,
    zoom: f32,
    navigation_command_seq: u64,
    frame_revision: u64,
    /// What the protocol recorder knows of the wire, when it records.
    trace_nav_epoch: u64,
    trace_live_resources: Vec<ResourceId>,
    /// The compressed pictures the browser keeps for the page.
    host_bytes: usize,
    /// The site's estimate of the page's realm, once it kept the page.
    site_bytes: usize,
}

impl ParkedPlacement {
    fn bytes(&self) -> usize { self.host_bytes.saturating_add(self.site_bytes) }
}

/// The parked placements of all tabs, oldest first.
#[derive(Default)]
pub(crate) struct HostBfCache {
    parked: VecDeque<ParkedPlacement>,
}

impl HostBfCache {
    pub(crate) fn len(&self) -> usize { self.parked.len() }

    pub(crate) fn bytes(&self) -> usize { self.parked.iter().map(ParkedPlacement::bytes).sum() }

    pub(crate) fn holds_wire(&self, wire: u64) -> bool { self.parked.iter().any(|p| p.wire_id == wire) }

    fn take(&mut self, keep: impl Fn(&ParkedPlacement) -> bool) -> Vec<ParkedPlacement> {
        let (kept, taken): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.parked).into_iter().partition(keep);
        self.parked = kept;
        taken.into()
    }
}

impl NativeBackend {
    /// Whether the page on screen in tab `id` can be parked as `start` leaves it: a live
    /// placement of a site (a blank or opaque page has a thread of its own, cheaper to start
    /// again) left for an entry that keeps it in the history, with no child sites, commands
    /// waiting, sign-in, opener, capture, sound, 3D or prompt.
    pub(super) fn can_park(&self, id: TabId, start: &Start) -> bool {
        let Some(tab) = self.tabs.get(&id) else { return false };
        // The document on screen; the history's cursor runs behind a quick Back and Forward.
        let Some(document) = tab.latest_frame.as_ref().map(|frame| frame.nav_epoch) else { return false };
        let leaves = match start {
            Start::Navigate { .. } | Start::Html { .. } => true,
            Start::Traverse(index) => tab.history.get(*index).is_some_and(|entry| entry.document != document),
            Start::Transfer(transfer) => transfer.leaves_entry(),
            Start::Replace(_) => false,
        };
        let entry = (0..tab.history.len()).filter_map(|i| tab.history.get(i)).find(|entry| entry.document == document);
        let private = private_url(&tab.intended_url) || entry.is_none_or(|entry| private_url(&entry.url));
        leaves && !private && !tab.site_key.0.starts_with("opaque:") && self.has_live_placement(id)
            && tab.embedded.is_empty() && tab.retry.is_empty() && tab.video_sources.is_empty() && tab.prompt.is_none()
            && !self.popup_members.contains_key(&id) && tab.capture == wt::rtc::ActiveCaptureState::default()
            && !tab.audio.web_audio && !tab.audio.playing && !tab.web3d.active
    }

    /// Parks the tab's placement: the site freezes the page, and the tab's resources, compositor
    /// and frame are kept for it. False, the placement left as it is, when the site's inbox is full.
    pub(super) fn park(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) -> bool {
        let Some(tab) = self.tabs.get(&id) else { return false };
        let (key, wire) = (tab.site_key.clone(), tab.wire_id);
        let Some(document) = tab.latest_frame.as_ref().map(|frame| frame.nav_epoch) else { return false };
        let Some(entry) = self.transports.get_mut(&key) else { return false };
        if entry.transport.send(SiteCommand::FreezeTab { tab_id: wire }).is_err() { return false; }
        entry.tabs.remove(&id);
        entry.parked_wires.insert(wire);
        self.wire_to_tab.remove(&wire);
        self.unanswered(id, makepad_web_runtime::SiteError::Disconnected);
        let shown = self.active == Some(id);
        let Some(tab) = self.tabs.get_mut(&id) else { return false };
        if let Some(view) = &mut tab.scene { view.release(); }
        let (mut resources, mut compositor, display_list) = if shown {
            let list = surface.display_list().cloned();
            let mut resources = WebResourceStore::new();
            std::mem::swap(surface.resources(), &mut resources);
            (resources, std::mem::take(surface.compositor_mut()), list)
        } else {
            (std::mem::replace(&mut tab.resources, WebResourceStore::new()), std::mem::take(&mut tab.compositor), tab.display_list.take())
        };
        resources.shed_background_memory();
        // The site answers the cycle out to a wire nobody reads now.
        if let Some((cycle_id, _)) = compositor.in_flight_cycle.take() {
            self.trace.record(ProtocolEvent::RenderAck { tab_id: wire, cycle_id });
        }
        compositor.cancelable_wheel = None;
        let host_bytes = resources.image_memory_stats().compressed_bytes;
        tab.wire_id = 0;
        (tab.focused_surface, tab.hovered_surface, tab.wheel_site) = (None, None, None);
        let parked = ParkedPlacement {
            tab_id: id, document, site_key: key, wire_id: wire,
            storage_grant: tab.storage_grant.take(), frame_responses: tab.frame_responses.take(),
            resources, compositor, display_list, latest_frame: tab.latest_frame.take(), scene: tab.scene.take(),
            chrome: tab.chrome.clone(), cursor: tab.cursor, stats: tab.stats, zoom: tab.zoom,
            navigation_command_seq: tab.navigation_command_seq, frame_revision: tab.frame_revision,
            trace_nav_epoch: tab.trace_nav_epoch, trace_live_resources: std::mem::take(&mut tab.trace_live_resources),
            host_bytes, site_bytes: 0,
        };
        self.bfcache.parked.push_back(parked);
        self.trim_parked(cx);
        true
    }

    /// Leaves the tab's page for `start`: parked when it can be, else closed.
    pub(super) fn leave_placement(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, start: &Start) {
        let shown = self.active == Some(id);
        if let Some(tab) = self.tabs.get_mut(&id) {
            let compositor = if shown { surface.compositor() } else { &tab.compositor };
            if let Some(frame) = &compositor.committed {
                tab.history.save_scroll(frame.nav_epoch, compositor.local_scroll);
            }
        }
        if !(self.can_park(id, start) && self.park(cx, surface, id)) { self.unplace(cx, surface, id); }
    }

    /// Goes to history entry `index` of tab `id` by thawing its parked placement, the page now
    /// shown parked in turn: its frame is on screen at the next beat. False when none is parked
    /// for the entry (or its site is gone).
    pub(super) fn thaw(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, index: usize) -> bool {
        let Some(document) = self.tabs.get(&id).and_then(|tab| tab.history.get(index)).map(|entry| entry.document) else { return false };
        let mut found = self.bfcache.take(|p| p.tab_id != id || p.document != document);
        let Some(mut parked) = found.pop() else { return false };
        if !self.transports.get(&parked.site_key).is_some_and(|e| e.transport.is_alive()) {
            self.drop_parked(cx, parked);
            return false;
        }
        self.leave_placement(cx, surface, id, &Start::Traverse(index));
        let shown = self.active == Some(id);
        let (raw, dark, monitoring, network) = (self.viewport, self.dark, self.perf_monitoring_active(), self.network_tools_open());
        let Some(tab) = self.tabs.get_mut(&id) else { return false };
        tab.reset_document();
        if shown {
            surface.resources().clear_with_cx(cx);
            std::mem::swap(surface.resources(), &mut parked.resources);
            *surface.compositor_mut() = parked.compositor;
            surface.set_cursor(parked.cursor);
            cx.a11y.retire_parts(self.webview_uid.0);
        } else {
            tab.resources.clear_with_cx(cx);
            std::mem::swap(&mut tab.resources, &mut parked.resources);
            tab.compositor = parked.compositor;
        }
        let wire = parked.wire_id;
        tab.intended_url = tab.history.get(index).map(|entry| entry.url.clone()).unwrap_or_default();
        tab.site_key = parked.site_key.clone();
        tab.wire_id = wire;
        (tab.storage_grant, tab.frame_responses) = (parked.storage_grant, parked.frame_responses);
        (tab.latest_frame, tab.scene, tab.chrome) = (parked.latest_frame, parked.scene, parked.chrome);
        (tab.cursor, tab.stats, tab.frame_revision) = (parked.cursor, parked.stats, parked.frame_revision);
        tab.navigation_command_seq = parked.navigation_command_seq;
        (tab.trace_nav_epoch, tab.trace_live_resources) = (parked.trace_nav_epoch, parked.trace_live_resources);
        // The frame the page left shows at once; the site's next one replaces it.
        let list = parked.display_list.filter(|_| parked.zoom == tab.zoom).or_else(|| tab.make_surface_list());
        if shown {
            match list {
                Some(list) => surface.set_display_list_with_gen(cx, list, tab.structure_gen(), tab.zoom),
                None => surface.clear_display_list(cx),
            }
        } else {
            tab.display_list = list;
        }
        tab.viewport = raw.map(|raw| crate::zoom::page_viewport(raw, tab.zoom));
        let (width, height, dpi) = tab.viewport.unwrap_or(FALLBACK_VIEWPORT);
        let site = parked.site_key;
        let history = Arc::new(tab.history.for_site(|u| site.owns(u) && tab.storage_grant.as_ref().is_none_or(|g|
            makepad_web_net::Url::parse(u).is_ok_and(|url| g.origin() == &url.origin()))));
        let (documents, muted) = (tab.documents, tab.muted);
        self.wire_to_tab.insert(wire, id);
        if let Some(entry) = self.transports.get_mut(&site) {
            entry.parked_wires.remove(&wire);
            entry.tabs.insert(id);
        }
        self.send_tab(cx, surface, id, |tab_id| SiteCommand::ThawTab {
            tab_id, history, documents, index, viewport: wt::Size::new(width, height), dpi, dark, visible: shown,
            network_tools_open: shown && network,
        });
        self.send_tab(cx, surface, id, |tab_id| SiteCommand::Page { tab_id, cmd: wt::PageCommand::SetMuted(muted) });
        if shown && monitoring { self.send_tab(cx, surface, id, |tab_id| SiteCommand::SetPerfMonitoring { tab_id, enabled: true }); }
        self.changed = true;
        surface.redraw(cx);
        true
    }

    /// The site's answer to `FreezeTab` for `wire` on `key`: a kept page counts its bytes and
    /// names its document (the frame shown may be older), one that is not (or no longer) kept goes.
    pub(super) fn freeze_outcome(&mut self, cx: &mut Cx, key: &SiteKey, wire: u64, document: u64, eligible: bool, approx_bytes: usize) {
        let mut found = self.bfcache.take(|p| p.wire_id != wire || p.site_key != *key);
        let Some(mut parked) = found.pop() else { return };
        if !eligible { return self.drop_parked(cx, parked); }
        (parked.document, parked.site_bytes) = (document, approx_bytes);
        self.bfcache.parked.push_back(parked);
        self.trim_parked(cx);
    }

    /// Lets a parked page go: the site closes it, and its thread ends when nothing else is on it.
    fn drop_parked(&mut self, cx: &mut Cx, mut parked: ParkedPlacement) {
        parked.resources.clear_with_cx(cx);
        let Some(entry) = self.transports.get_mut(&parked.site_key) else { return };
        entry.placements.remove(parked.wire_id);
        entry.parked_wires.remove(&parked.wire_id);
        // A close is never refused for a full inbox.
        let _ = entry.transport.send(SiteCommand::CloseTab { tab_id: parked.wire_id });
        if entry.tabs.is_empty() && entry.parked_wires.is_empty() {
            if let Some(entry) = self.transports.remove(&parked.site_key) { Self::retire(cx, entry); }
        }
    }

    /// Lets go of the parked pages `drop` names.
    fn drop_parked_where(&mut self, cx: &mut Cx, drop: impl Fn(&ParkedPlacement) -> bool) {
        for parked in self.bfcache.take(|p| !drop(p)) { self.drop_parked(cx, parked); }
    }

    /// Keeps the parked pages within their bounds, the oldest going first.
    fn trim_parked(&mut self, cx: &mut Cx) {
        let (count, bytes) = parked_limits(&cx.hardware_budgets());
        while self.bfcache.len() > count || (self.bfcache.len() > 1 && self.bfcache.bytes() > bytes) {
            let Some(oldest) = self.bfcache.parked.pop_front() else { return };
            self.drop_parked(cx, oldest);
        }
    }

    /// Before a page starts on a machine short of memory: parked pages go, all of them or the
    /// older half, and the sites drop their own and collect their garbage.
    pub(super) fn relieve_memory(&mut self, cx: &mut Cx, pressure: Option<MemoryPressure>) {
        let Some(pressure) = pressure else { return };
        let (keep, level) = match pressure {
            MemoryPressure::Critical => (0, MemoryPressureLevel::Critical),
            MemoryPressure::Moderate => (self.bfcache.len() / 2, MemoryPressureLevel::Moderate),
        };
        while self.bfcache.len() > keep {
            let Some(oldest) = self.bfcache.parked.pop_front() else { break };
            self.drop_parked(cx, oldest);
        }
        for entry in self.transports.values_mut() {
            // A site too busy to hear it hears it at the next page's start.
            let _ = entry.transport.send(SiteCommand::MemoryPressure(level));
        }
    }

    /// The parked pages of tab `id` whose history entry is gone (a new entry dropped those
    /// ahead of it, or the page was loaded again) go.
    pub(super) fn prune_parked(&mut self, cx: &mut Cx, id: TabId) {
        let Some(tab) = self.tabs.get(&id) else { return self.drop_parked_where(cx, |p| p.tab_id == id) };
        let live = |document: u64| (0..tab.history.len()).any(|i| tab.history.get(i).is_some_and(|e| e.document == document));
        let gone: Vec<u64> = self.bfcache.parked.iter().filter(|p| p.tab_id == id && !live(p.document)).map(|p| p.wire_id).collect();
        if !gone.is_empty() { self.drop_parked_where(cx, |p| gone.contains(&p.wire_id)); }
    }

    /// The parked pages of a closed tab go.
    pub(super) fn drop_parked_tab(&mut self, cx: &mut Cx, id: TabId) {
        self.drop_parked_where(cx, |p| p.tab_id == id);
    }

    /// News `wire`, a parked page, cannot take lets it go: a storage change (a frozen page never
    /// sees another document change its storage under it), or a resource batch its store missed.
    /// False when `wire` is not parked.
    pub(super) fn evict_parked_wire(&mut self, cx: &mut Cx, wire: u64) -> bool {
        if !self.bfcache.holds_wire(wire) { return false; }
        self.drop_parked_where(cx, |p| p.wire_id == wire);
        true
    }

    /// The parked pages of a site whose thread is gone: their resources go, and nothing is sent.
    pub(super) fn forget_parked_site(&mut self, cx: &mut Cx, key: &SiteKey) {
        for mut parked in self.bfcache.take(|p| p.site_key != *key) { parked.resources.clear_with_cx(cx); }
    }

    /// App exit: every parked page's resources go with the sites.
    pub(super) fn forget_all_parked(&mut self, cx: &mut Cx) {
        for mut parked in self.bfcache.take(|_| false) { parked.resources.clear_with_cx(cx); }
    }

    /// How many placements are parked, and the bytes they hold.
    #[cfg(test)]
    pub(crate) fn parked_placements(&self) -> (usize, usize) { (self.bfcache.len(), self.bfcache.bytes()) }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use makepad_widgets::makepad_platform::hardware_budgets::{HardwareCaps, PlatformClass};

    #[test]
    fn a_four_gigabyte_board_keeps_less_and_a_desktop_what_it_did() {
        const MIB: usize = 1 << 20;
        let at = |ram: u64| {
            let budgets = HardwareBudgets::from_caps(&HardwareCaps { physical_memory_bytes: ram << 30, ..HardwareCaps::unknown(PlatformClass::Desktop) });
            let shares = CacheShares::of(&budgets);
            (parked_limits(&budgets), [shares.scripts, shares.responses, shares.pages.cache_bytes, shares.pages.tx_dirty_budget].map(|bytes| bytes / MIB))
        };
        assert_eq!(at(16), ((MAX_PARKED, MAX_PARKED_BYTES), [48, 32, 32, 16]));
        assert_eq!(at(4), ((4, 48 * MIB), [24, 16, 16, 8]));
        assert_eq!(at(2), ((2, 48 * MIB), [12, 8, 8, 4]));
    }
}
