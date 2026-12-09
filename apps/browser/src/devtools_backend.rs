#![forbid(unsafe_code)]
//! DevTools over the site threads: panes ask the shown page's site with a bounded timeout
//! (`TOOL_TIMEOUT`) and show nothing new when it is busy; draws never ask. A pane is told to
//! refresh when the tab's news revision moves.

use crate::native_backend::{NativeBackend, TOOL_TIMEOUT};
use crate::{devtools::DevToolsTab, tabs::TabId, WebView};
use makepad_web_renderer::{wt, WebSurface};
use makepad_web_runtime::{
    DevToolsBoxModel, DevToolsDomSnapshot, DevToolsHighlightGeometry, DevToolsMatchedStyles, DevToolsNetEntry,
    DevToolsSourceEntry, DevToolsStorageKind, DevToolsStyleEntry, PerfFrameSample, PerfRollingStats, PerfTrace,
    SiteCommand, SiteQuery, SiteReply,
};
use makepad_widgets::*;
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

impl NativeBackend {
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
        cx.widget_action(self.webview_uid, crate::WebViewAction::DevToolsChanged);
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
    /// The shown page's answer to a DevTools question, or `None` when it has none in time.
    pub(crate) fn devtools_query(&self, query: SiteQuery) -> Option<SiteReply> {
        self.native.as_ref()?.query_tab(self.active_id()?, query, TOOL_TIMEOUT).ok()
    }

    /// A DevTools edit of the shown page; its news is taken at once.
    pub(crate) fn devtools_edit(&mut self, cx: &mut Cx, query: SiteQuery) -> Option<SiteReply> {
        let id = self.active_id()?;
        let reply = self.native.as_mut()?.query_tab_now(cx, &mut self.native_surface, id, query, TOOL_TIMEOUT).ok();
        self.after_native(cx);
        reply
    }

    pub fn devtools_dom_snapshot(&self, max_nodes: usize) -> Option<DevToolsDomSnapshot> {
        match self.devtools_query(SiteQuery::DomSnapshot { max_nodes })? { SiteReply::DomSnapshot(s) => Some(s), _ => None }
    }

    pub fn devtools_node_styles(&self, node_id: u32) -> (Vec<DevToolsStyleEntry>, Option<DevToolsBoxModel>) {
        match self.devtools_query(SiteQuery::NodeStyles { node_id }) { Some(SiteReply::NodeStyles(s, m)) => (s, m), _ => Default::default() }
    }

    pub fn devtools_matched_rules(&self, node_id: u32) -> DevToolsMatchedStyles {
        match self.devtools_query(SiteQuery::MatchedRules { node_id }) { Some(SiteReply::MatchedRules(m)) => m, _ => Default::default() }
    }

    pub fn devtools_inspected_node(&self) -> Option<u32> {
        match self.devtools_query(SiteQuery::InspectedNode)? { SiteReply::InspectedNode(n) => n, _ => None }
    }

    pub fn devtools_set_inspected_node(&self, node_id: Option<u32>) {
        self.devtools_query(SiteQuery::SetInspectedNode { node_id });
    }

    pub fn devtools_hit_test(&self, point: wt::Point) -> Option<DevToolsHighlightGeometry> {
        match self.devtools_query(SiteQuery::HitTest { point })? { SiteReply::HitTest(g) => g, _ => None }
    }

    pub fn devtools_highlight_geometry(&self, node_id: u32) -> Option<DevToolsHighlightGeometry> {
        match self.devtools_query(SiteQuery::HighlightGeometry { node_id })? { SiteReply::HighlightGeometry(g) => g, _ => None }
    }

    /// The network log's revision and entries.
    pub fn devtools_network(&self) -> Option<(u64, Vec<DevToolsNetEntry>)> {
        match self.devtools_query(SiteQuery::NetworkSnapshot)? { SiteReply::NetworkSnapshot { revision, entries } => Some((revision, entries)), _ => None }
    }

    pub fn devtools_network_entry(&self, id: u64) -> Option<DevToolsNetEntry> {
        match self.devtools_query(SiteQuery::NetworkEntry { id })? { SiteReply::NetworkEntry(e) => e, _ => None }
    }

    pub fn devtools_sources(&self) -> Option<Vec<DevToolsSourceEntry>> {
        match self.devtools_query(SiteQuery::Sources)? { SiteReply::Sources(s) => Some(s), _ => None }
    }

    pub fn devtools_source_content(&self, id: u64) -> Option<String> {
        match self.devtools_query(SiteQuery::SourceContent { id })? { SiteReply::SourceContent(s) => s, _ => None }
    }

    pub fn devtools_storage_entries(&self, kind: DevToolsStorageKind) -> Option<Vec<(String, String)>> {
        match self.devtools_query(SiteQuery::StorageEntries { kind })? { SiteReply::StorageEntries(e) => Some(e), _ => None }
    }

    pub fn devtools_perf_rolling(&self) -> Option<PerfRolling> {
        match self.devtools_query(SiteQuery::PerfRolling)? {
            SiteReply::PerfRolling { revision, recording, frames, stats } => Some(PerfRolling { revision, recording, frames, stats }),
            _ => None,
        }
    }

    /// The trace of the shown tab's last finished recording.
    pub fn devtools_perf_last_trace(&self) -> Option<Arc<PerfTrace>> {
        self.native.as_ref()?.tabs.get(&self.active_id()?)?.perf.last_trace.clone()
    }

    pub fn devtools_start_perf_recording(&mut self, cx: &mut Cx) -> Option<()> {
        self.devtools_edit(cx, SiteQuery::StartPerfRecording)?;
        let id = self.active_id()?;
        self.native.as_mut()?.tabs.get_mut(&id)?.perf.recording = true;
        Some(())
    }

    pub fn devtools_stop_perf_recording(&mut self, cx: &mut Cx) -> Option<Arc<PerfTrace>> {
        let SiteReply::StopPerfRecording(trace) = self.devtools_edit(cx, SiteQuery::StopPerfRecording)? else { return None };
        let id = self.active_id()?;
        let perf = &mut self.native.as_mut()?.tabs.get_mut(&id)?.perf;
        perf.recording = false;
        perf.last_trace = Some(Arc::new(trace));
        perf.last_trace.clone()
    }

    pub(crate) fn inspect_tab(&mut self, tab: Option<DevToolsTab>) {
        if let Some(native) = &mut self.native {
            if tab.is_none() && native.inspector.is_some() { native.stop_recordings(); }
            native.inspector = tab;
            native.sync_perf_monitoring();
        }
    }

    pub(crate) fn set_inline_style(&mut self, cx: &mut Cx, node_id: u32, css: &str) {
        self.devtools_edit(cx, SiteQuery::SetInlineStyleAttr { node_id, css_text: css.to_string() });
    }
}

pub(crate) fn export_trace(path: &Path, trace: &PerfTrace) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let file = crate::downloads::StagedFile::write(parent, trace.to_chrome_trace_json().as_bytes())?;
    std::fs::rename(&file.0, path)
}
