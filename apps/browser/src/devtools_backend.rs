#![forbid(unsafe_code)]
//! DevTools over the site threads. A pane asks the shown page and shows the newest answer it
//! has; a later one tells it to refresh (`DevToolsChanged`), so nothing here waits for a page and
//! a busy one leaves the pane as it was. A pane is told to refresh when the tab's news revision
//! moves, too; draws never ask.

use crate::native_backend::{NativeBackend, TabPerf};
use crate::{devtools::DevToolsTab, tabs::TabId, WebView};
use makepad_web_renderer::WebSurface;
use makepad_web_runtime::{
    DevToolsBoxModel, DevToolsDomSnapshot, DevToolsMatchedStyles, DevToolsNetEntry,
    DevToolsSourceEntry, DevToolsStorageKind, DevToolsStyleEntry, PerfFrameSample, PerfRollingStats, PerfTrace,
    SiteCommand, SiteError, SiteQuery, SiteReply,
};
use makepad_widgets::*;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Panes that list the page's news refresh at most this often: every committed frame moves the
/// tab's news, and each refresh asks the site. The Performance pane follows every frame.
const INSPECTOR_INTERVAL: Duration = Duration::from_millis(250);

/// The Performance pane's view of the live rolling window.
pub(crate) struct PerfRolling {
    pub revision: u64,
    pub recording: bool,
    pub frames: Vec<PerfFrameSample>,
    pub stats: PerfRollingStats,
}

/// What the open pane has asked the shown page, question by question. A question has one request
/// under way at most and is asked again only once the page may answer differently.
#[derive(Default)]
pub(crate) struct PaneAnswers {
    /// The tab, its placement and its document, which the answers are about.
    page: Option<(TabId, u64, u64)>,
    /// Counts what may change an answer: the page's news, an edit, another pane.
    epoch: u64,
    /// The epoch of the last edit: answers asked for before it do not show it.
    edited: u64,
    questions: HashMap<String, Question>,
    /// An answer came that the pane has not been told of.
    news: bool,
    /// How the last storage edit went.
    storage_edit: Option<Result<(), String>>,
}

#[derive(Default)]
struct Question { asked: Option<u64>, waiting: bool, answer: Option<(u64, SiteReply)> }

impl PaneAnswers {
    /// The page may answer differently from now on.
    pub(crate) fn expire(&mut self) { self.epoch += 1; }

    /// What the page answered before now is not shown again.
    fn renew(&mut self) {
        self.expire();
        self.edited = self.epoch;
    }

    /// Forgets every answer: another pane is shown, or none.
    fn reset(&mut self) { *self = Self { epoch: self.epoch + 1, edited: self.edited, ..Self::default() }; }

    /// Whether the pane has answers to take up, asked once.
    pub(crate) fn take_news(&mut self) -> bool { std::mem::take(&mut self.news) }
}

impl NativeBackend {
    /// The shown page drew something new: the open pane asks it again.
    pub(crate) fn page_changed(&mut self, cx: &mut Cx) {
        self.panes.expire();
        cx.widget_action(self.webview_uid, crate::WebViewAction::DevToolsChanged);
    }

    /// Tells the open pane to refresh when the inspected tab sent news it may show. Returns how
    /// long a throttled refresh waits; the caller asks again then.
    pub(crate) fn notify_inspector(&mut self, cx: &mut Cx, id: TabId) -> Option<Duration> {
        let pane = self.inspector?;
        if !matches!(pane, DevToolsTab::Network | DevToolsTab::Performance | DevToolsTab::Sources) { return None; }
        let tab = self.tabs.get(&id)?;
        let perf = pane == DevToolsTab::Performance;
        let key = Some((id, pane, if perf { tab.perf.revision } else { tab.revision }));
        if self.inspector_revision == key { return None; }
        let same_pane = self.inspector_revision.is_some_and(|(i, p, _)| i == id && p == pane);
        let wait = self.inspector_sent.map_or(Duration::ZERO, |at| INSPECTOR_INTERVAL.saturating_sub(at.elapsed()));
        if same_pane && !perf && !wait.is_zero() { return Some(wait); }
        self.inspector_revision = key;
        self.inspector_sent = Some(Instant::now());
        self.page_changed(cx);
        None
    }

    /// The draw's raster numbers for the page's perf record, sent without waiting for an answer.
    pub(crate) fn record_draw(&mut self, id: TabId, surface: &WebSurface) {
        let monitoring = self.perf_monitoring_active();
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        if !monitoring && !tab.perf.recording { return; }
        let Some(entry) = self.transports.get(&tab.site_key).filter(|_| tab.wire_id != 0) else { return };
        let profile = surface.render_profile_snapshot();
        let query = SiteQuery::RecordRenderProfile {
            raster_plan_us: profile.paint_plan_us, raster_draw_us: profile.draw_submit_us,
            gpu_upload_us: std::mem::take(&mut tab.upload_us),
            glyph_hit_pct: profile.glyph_width_cache.hit_rate_pct(), image_hit_pct: profile.image_cache.hit_rate_pct(),
            svg_hit_pct: profile.svg_raster_cache.hit_rate_pct(),
            culled_items: profile.paint_stats.culled, layers: profile.paint_stats.layers,
        };
        // Request id 0: the reply is dropped with the site's news.
        let _ = entry.transport.send(SiteCommand::Query { req_id: 0, tab_id: tab.wire_id, query });
    }

    /// Ends every page's perf recording (DevTools closed), without waiting.
    fn stop_recordings(&mut self) {
        for tab in self.tabs.values_mut() {
            if std::mem::take(&mut tab.perf.recording) {
                if let Some(entry) = self.transports.get(&tab.site_key) {
                    let _ = entry.transport.send(SiteCommand::Query { req_id: 0, tab_id: tab.wire_id, query: SiteQuery::StopPerfRecording });
                }
            }
            if !self.perf_hud_active { tab.upload_us = 0; }
        }
    }
}

impl WebView {
    /// The shown tab and the document its last frame shows.
    pub(crate) fn shown_document(&self) -> Option<(TabId, u64)> {
        let id = self.active_id()?;
        Some((id, self.native.as_ref()?.latest_frame(id).map_or(0, |f| f.nav_epoch)))
    }

    /// The shown page's newest answer to a DevTools question; `None` while there is none, or none
    /// since the last edit. Asks the page when it may answer differently by now.
    fn devtools_reply(&mut self, cx: &mut Cx, query: SiteQuery) -> Option<&SiteReply> {
        let (id, document) = self.shown_document()?;
        let native = self.native.as_mut()?;
        let page = Some((id, native.tabs.get(&id)?.wire_id, document));
        if native.panes.page != page {
            native.panes.questions.clear();
            native.panes.storage_edit = None;
            native.panes.page = page;
        }
        let epoch = native.panes.epoch;
        let key = format!("{query:?}");
        let question = native.panes.questions.entry(key.clone()).or_default();
        if !question.waiting && question.asked != Some(epoch) {
            (question.asked, question.waiting) = (Some(epoch), true);
            let asked = key.clone();
            self.ask(cx, id, query, move |view, _, reply| {
                let Some(panes) = view.native.as_mut().map(|n| &mut n.panes).filter(|p| p.page == page) else { return };
                let Some(question) = panes.questions.get_mut(&asked).filter(|q| q.asked == Some(epoch)) else { return };
                question.waiting = false;
                if let Ok(reply) = reply {
                    question.answer = Some((epoch, reply));
                    panes.news = true;
                }
            });
        }
        let panes = &self.native.as_ref()?.panes;
        let (asked, reply) = panes.questions.get(&key)?.answer.as_ref()?;
        (*asked >= panes.edited).then_some(reply)
    }

    fn devtools_query(&mut self, cx: &mut Cx, query: SiteQuery) -> Option<SiteReply> {
        self.devtools_reply(cx, query).cloned()
    }

    /// What the page answered so far no longer counts: the next refresh asks it anew.
    pub(crate) fn devtools_renew(&mut self) {
        if let Some(native) = &mut self.native { native.panes.renew(); }
    }

    /// A DevTools edit of the shown page. The page takes it before any question asked after it,
    /// and no answer from before it is shown again.
    pub(crate) fn devtools_edit(&mut self, cx: &mut Cx, query: SiteQuery,
        then: impl FnOnce(&mut WebView, &mut Cx, TabId, Result<SiteReply, SiteError>) + 'static) {
        let (Some(id), Some(native)) = (self.active_id(), &mut self.native) else { return };
        native.panes.renew();
        self.ask(cx, id, query, move |view, cx, reply| {
            then(view, cx, id, reply);
            if let Some(native) = &mut view.native { native.panes.news = true; }
        });
        self.after_native(cx);
    }

    pub fn devtools_dom_snapshot(&mut self, cx: &mut Cx, max_nodes: usize) -> Option<DevToolsDomSnapshot> {
        match self.devtools_query(cx, SiteQuery::DomSnapshot { max_nodes })? { SiteReply::DomSnapshot(s) => Some(s), _ => None }
    }

    /// Start the next batch before returning to the UI. A reply triggers
    /// DevToolsChanged even if this document never schedules another frame.
    pub(crate) fn request_dom_branch(&mut self, cx: &mut Cx, max_nodes: usize) {
        if self.devtools_reply(cx, SiteQuery::DomSnapshot { max_nodes }).is_some() {
            cx.widget_action(self.widget_uid(), crate::WebViewAction::DevToolsChanged);
        }
    }

    /// Move a branch into the Elements tree once, without also keeping
    /// every previously expanded branch in the pane's answer cache.
    pub(crate) fn take_dom_branch(&mut self, cx: &mut Cx, max_nodes: usize) -> Option<DevToolsDomSnapshot> {
        let query = SiteQuery::DomSnapshot { max_nodes };
        let key = format!("{query:?}");
        self.devtools_reply(cx, query)?;
        let panes = &mut self.native.as_mut()?.panes;
        if panes.questions.get(&key)?.waiting { return None; }
        let (_, reply) = panes.questions.remove(&key)?.answer?;
        match reply { SiteReply::DomSnapshot(snapshot) => Some(snapshot), _ => None }
    }

    pub fn devtools_node_styles(&mut self, cx: &mut Cx, node_id: u32) -> Option<(Vec<DevToolsStyleEntry>, Option<DevToolsBoxModel>)> {
        match self.devtools_query(cx, SiteQuery::NodeStyles { node_id })? { SiteReply::NodeStyles(s, m) => Some((s, m)), _ => None }
    }

    pub fn devtools_matched_rules(&mut self, cx: &mut Cx, node_id: u32) -> Option<DevToolsMatchedStyles> {
        match self.devtools_query(cx, SiteQuery::MatchedRules { node_id })? { SiteReply::MatchedRules(m) => Some(m), _ => None }
    }

    pub fn devtools_inspected_node(&mut self, cx: &mut Cx) -> Option<u32> {
        match self.devtools_query(cx, SiteQuery::InspectedNode)? { SiteReply::InspectedNode(n) => n, _ => None }
    }

    /// The node `$0` names in the page's console.
    pub fn devtools_set_inspected_node(&mut self, cx: &mut Cx, node_id: Option<u32>) {
        let Some(id) = self.active_id() else { return };
        self.ask(cx, id, SiteQuery::SetInspectedNode { node_id }, |_, _, _| {});
    }

    /// The network log's revision and entries.
    pub fn devtools_network(&mut self, cx: &mut Cx) -> Option<(u64, &[DevToolsNetEntry])> {
        match self.devtools_reply(cx, SiteQuery::NetworkSnapshot)? {
            SiteReply::NetworkSnapshot { revision, entries } => Some((*revision, entries)),
            _ => None,
        }
    }

    /// `Some(None)` for a request the page no longer has.
    pub fn devtools_network_entry(&mut self, cx: &mut Cx, id: u64) -> Option<Option<DevToolsNetEntry>> {
        match self.devtools_query(cx, SiteQuery::NetworkEntry { id })? { SiteReply::NetworkEntry(e) => Some(e), _ => None }
    }

    pub fn devtools_sources(&mut self, cx: &mut Cx) -> Option<Vec<DevToolsSourceEntry>> {
        match self.devtools_query(cx, SiteQuery::Sources)? { SiteReply::Sources(s) => Some(s), _ => None }
    }

    /// The source's text (`Some(None)` when the page has none), handed over rather than kept.
    pub fn devtools_source_content(&mut self, cx: &mut Cx, id: u64) -> Option<Option<String>> {
        let query = SiteQuery::SourceContent { id };
        let key = format!("{query:?}");
        let text = match self.devtools_query(cx, query)? { SiteReply::SourceContent(s) => s, _ => None };
        if let Some(native) = &mut self.native { native.panes.questions.remove(&key); }
        Some(text)
    }

    pub fn devtools_storage_entries(&mut self, cx: &mut Cx, kind: DevToolsStorageKind) -> Option<Vec<(String, String)>> {
        match self.devtools_query(cx, SiteQuery::StorageEntries { kind })? { SiteReply::StorageEntries(e) => Some(e), _ => None }
    }

    /// Makes the edits in order; one the page refuses ends them.
    pub(crate) fn devtools_edit_storage(&mut self, cx: &mut Cx, mut edits: VecDeque<SiteQuery>) {
        let Some(edit) = edits.pop_front() else { return };
        self.devtools_edit(cx, edit, move |view, cx, id, reply| {
            let result = match reply {
                Ok(SiteReply::SetStorageEntry(result)) => result,
                Ok(_) => Ok(()),
                Err(error) => Err(error.to_string()),
            };
            if view.active_id() != Some(id) { return; }
            if result.is_ok() && !edits.is_empty() { return view.devtools_edit_storage(cx, edits); }
            if let Some(native) = &mut view.native { native.panes.storage_edit = Some(result); }
        });
    }

    /// How the last storage edit went, told once.
    pub(crate) fn take_storage_edit(&mut self) -> Option<Result<(), String>> {
        self.native.as_mut()?.panes.storage_edit.take()
    }

    pub fn devtools_perf_rolling(&mut self, cx: &mut Cx) -> Option<PerfRolling> {
        match self.devtools_query(cx, SiteQuery::PerfRolling)? {
            SiteReply::PerfRolling { revision, recording, frames, stats } => Some(PerfRolling { revision, recording, frames, stats }),
            _ => None,
        }
    }

    fn shown_perf(&mut self) -> Option<&mut TabPerf> {
        let id = self.active_id()?;
        Some(&mut self.native.as_mut()?.tabs.get_mut(&id)?.perf)
    }

    /// The trace of the shown tab's last finished recording.
    pub fn devtools_perf_last_trace(&mut self) -> Option<Arc<PerfTrace>> { self.shown_perf()?.last_trace.clone() }

    pub fn devtools_start_perf_recording(&mut self, cx: &mut Cx) {
        let Some(perf) = self.shown_perf() else { return };
        (perf.recording, perf.last_trace) = (true, None);
        self.devtools_edit(cx, SiteQuery::StartPerfRecording, |_, _, _, _| {});
    }

    /// Ends the recording; its trace is [`Self::devtools_perf_last_trace`] once the page sent it.
    pub fn devtools_stop_perf_recording(&mut self, cx: &mut Cx) {
        let Some(perf) = self.shown_perf() else { return };
        perf.recording = false;
        self.devtools_edit(cx, SiteQuery::StopPerfRecording, |view, _, id, reply| {
            let tab = view.native.as_mut().and_then(|n| n.tabs.get_mut(&id));
            if let (Some(tab), Ok(SiteReply::StopPerfRecording(trace))) = (tab, reply) { tab.perf.last_trace = Some(Arc::new(trace)); }
        });
    }

    pub fn devtools_clear_perf(&mut self, cx: &mut Cx) {
        if let Some(perf) = self.shown_perf() { perf.last_trace = None; }
        self.devtools_edit(cx, SiteQuery::PerfClear, |_, _, _, _| {});
    }

    pub(crate) fn inspect_tab(&mut self, cx: &mut Cx, tab: Option<DevToolsTab>) {
        if let Some(native) = &mut self.native {
            if tab.is_none() && native.inspector.is_some() { native.stop_recordings(); }
            native.inspector = tab;
            native.panes.reset();
            native.sync_perf_monitoring();
            native.sync_network_tools(cx, &mut self.native_surface);
        }
    }

    pub(crate) fn set_inline_style(&mut self, cx: &mut Cx, node_id: u32, css: &str) {
        self.devtools_edit(cx, SiteQuery::SetInlineStyleAttr { node_id, css_text: css.to_string() }, |_, _, _, _| {});
    }
}

pub(crate) fn export_trace(path: &Path, trace: &PerfTrace) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let file = crate::downloads::StagedFile::write(parent, trace.to_chrome_trace_json().as_bytes())?;
    std::fs::rename(&file.0, path)
}
