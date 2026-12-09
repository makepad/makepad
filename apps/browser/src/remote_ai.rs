//! Browser service calls, pending replies, and the native document's OS semantics.
#![forbid(unsafe_code)]

use crate::{
    ai::{self, batch_reply, cli_call, integer, ok, optional, page_json, parse_action, tail_reply, tool_error, Args},
    native_backend::{NativeBackend, PAGE_TIMEOUT},
    som_overlay::{self, CaptureRequest, Captures},
    tabs::TabId,
    webview::WebView,
    App,
};
use makepad_ai_services::{
    port::{AiServicePort, PortEvent},
    wire::{ServiceCall, ToolResult},
};
use makepad_strict_json::{obj, s, Value};
use makepad_web_renderer::{wt, DisplayListPainter, WebSurface};
use makepad_web_runtime::*;
use makepad_widgets::{makepad_platform::a11y_tree as ax, *};
use std::time::{Duration, Instant};

const NATIVE_REQUIRED: &str = "DOM accessibility and semantic actions require the native pure-Rust engine (--native)";
type Part = (u64, Option<u64>, ax::Node);

struct Wait {
    id: String,
    tab: TabId,
    condition: AiWaitCondition,
    options: AiSettleOptions,
    start: Instant,
    quiet: Option<(u64, Instant)>,
}
impl Wait {
    fn poll(&mut self, view: &mut WebView, now: Instant) -> Option<ToolResult> {
        let options = self.options;
        let Some(native) = view.native.as_ref().filter(|n| n.tabs.contains_key(&self.tab)) else {
            return Some(ToolResult::unavailable(&self.id, "tab closed"));
        };
        let condition = SiteQuery::A11yCheckCondition { condition: self.condition.clone(), options };
        let sample = match (native.query_tab(self.tab, condition, PAGE_TIMEOUT), native.query_tab(self.tab, SiteQuery::A11ySettleStatus, PAGE_TIMEOUT)) {
            (Ok(SiteReply::A11yCheckCondition(matched)), Ok(SiteReply::A11ySettleStatus(status))) => Some((matched, status)),
            _ => None,
        };
        let Some((matched, status)) = sample else {
            // A busy page is asked again on the next beat, until the wait runs out.
            return (now.duration_since(self.start) >= Duration::from_millis(options.timeout_ms))
                .then(|| ToolResult::unavailable(&self.id, "the page did not answer in time"));
        };
        if !matched || self.quiet.is_some_and(|(generation, _)| generation != status.dom_generation) {
            self.quiet = None;
        }
        let elapsed = now.duration_since(self.start);
        if matched
            && now.duration_since(self.quiet.get_or_insert((status.dom_generation, now)).1)
                >= Duration::from_millis(options.quiet_ms)
        {
            return Some(ok(
                &self.id,
                obj(vec![
                    ("matched", Value::Bool(true)),
                    ("elapsed_ms", integer(elapsed.as_millis() as u64)),
                    ("settled", Value::Bool(status.is_quiet(options.ignore_continuous_anims))),
                ]),
                "condition matched",
            ));
        }
        if elapsed < Duration::from_millis(options.timeout_ms) {
            return None;
        }
        let mut blockers = Vec::new();
        if !matched {
            blockers.push(s(format!("condition pending: {:?}", self.condition)));
        }
        if status.loading || !status.ready_state_complete {
            blockers.push(s("document loading"));
        }
        if status.inflight_fetches + status.inflight_xhrs + status.inflight_subresources != 0 {
            blockers.push(s("network requests pending"));
        }
        if status.dirty_pipeline || status.smooth_scroll_active || status.pending_observers {
            blockers.push(s("page updates pending"));
        }
        if !options.ignore_continuous_anims && status.pending_raf {
            blockers.push(s("animation pending"));
        }
        if blockers.is_empty() {
            blockers.push(s("quiet interval pending"));
        }
        let data = obj(vec![
            ("matched", Value::Bool(false)),
            ("blockers", Value::Arr(blockers)),
            ("elapsed_ms", integer(elapsed.as_millis() as u64)),
        ]);
        Some(ToolResult::timed_out(&self.id, &data.to_json()).with_data(data.to_json()))
    }
}

#[derive(Default)]
pub struct RemoteState {
    pub overlay: bool,
    marks: Option<(TabId, u64, u64, u32, u32, Vec<som_overlay::Badge>)>,
    waits: Vec<Wait>,
    pub(crate) captures: Captures,
    frame: NextFrame,
}
impl RemoteState {
    pub(crate) fn pending(&self) -> bool {
        !self.waits.is_empty() || self.captures.pending()
    }
    fn wake(&mut self, cx: &mut Cx) {
        if self.pending() && !cx.next_frame_is_pending(self.frame) {
            self.frame = cx.new_next_frame();
        }
    }
    fn cancel(&mut self, cx: &mut Cx, id: &str) {
        self.waits.retain(|w| w.id != id);
        self.captures.cancel(cx, id);
    }
    pub fn draw(
        &mut self,
        cx: &mut Cx2d,
        native: &mut NativeBackend,
        surface: &mut WebSurface,
        painter: &mut DisplayListPainter,
        rect: Rect,
        active: Option<TabId>,
        ink: &mut DrawColor,
    ) {
        let placement = active.and_then(|id| {
            let tab = native.tabs.get(&id)?;
            Some((tab.wire_id, tab.latest_frame.as_ref().map_or(0, |f| f.nav_epoch)))
        });
        self.captures.draw(cx, surface, painter, active, placement, ink);
        if let (true, Some(tab), Some(snapshot)) = (self.overlay, active, native.os_snapshot()) {
            let wire = native.tabs.get(&tab).map_or(0, |t| t.wire_id);
            let (w, h) = (rect.size.x as u32, rect.size.y as u32);
            if self
                .marks
                .as_ref()
                .is_none_or(|(t, wr, id, width, height, _)| (*t, *wr, *id, *width, *height) != (tab, wire, snapshot.snapshot_id, w, h))
            {
                self.marks = Some((tab, wire, snapshot.snapshot_id, w, h, som_overlay::place_badges(snapshot, w, h, true)));
            }
            som_overlay::draw_live(cx, ink, rect.pos, &self.marks.as_ref().unwrap().5);
        }
    }
}

impl App {
    pub(crate) fn open_ai_port(&mut self, cx: &mut Cx) {
        install();
        self.ai_port = AiServicePort::open(cx, ai::manifest());
    }
    pub(crate) fn drain_ai_port(&mut self, cx: &mut Cx, event: &Event) {
        let Some(port) = self.ai_port.as_mut() else {
            return;
        };
        let events = port.handle_event(cx, event);
        for event in events {
            self.browser_event(cx, event);
        }
        if self.ai_pending && matches!(event, Event::NextFrame(_) | Event::Signal) {
            if let Some((results, pending)) = self.with_webview(cx, |cx, v| {
                let results = v.poll_remote(cx, event);
                (results, v.remote.pending())
            }) {
                self.ai_pending = pending;
                for result in results {
                    self.ai_port.as_ref().unwrap().reply(result);
                }
            }
        }
    }
    pub(crate) fn browser_event(&mut self, cx: &mut Cx, event: PortEvent) {
        match event {
            PortEvent::Registered(_) => {
                self.ai_context.clear();
                self.refresh_ai_context_from_webview(cx);
            }
            PortEvent::Call(call) => {
                let result = self
                    .with_webview(cx, |cx, v| v.browser_call(cx, &call))
                    .unwrap_or_else(|| Some(ToolResult::unavailable(&call.call_id, "the browser view is not ready")));
                if result.is_none() {
                    self.ai_pending = true;
                }
                if let (Some(port), Some(result)) = (self.ai_port.as_ref(), result) {
                    port.reply(result);
                }
            }
            PortEvent::Cancel { call_id } => {
                self.ai_pending = self
                    .with_webview(cx, |cx, v| {
                        v.remote.cancel(cx, &call_id);
                        v.remote.pending()
                    })
                    .unwrap_or(false);
            }
            _ => {}
        }
    }
}

impl WebView {
    pub(crate) fn poll_remote(&mut self, cx: &mut Cx, event: &Event) -> Vec<ToolResult> {
        if !self.remote.pending() || !(matches!(event, Event::Signal) || self.remote.frame.is_event(event).is_some()) {
            return Vec::new();
        }
        let mut results = self.remote.captures.poll(cx, self.active_id());
        let mut pending = std::mem::take(&mut self.remote.waits);
        let now = Instant::now();
        pending.retain_mut(|w| {
            if let Some(r) = w.poll(self, now) {
                results.push(r);
                false
            } else {
                true
            }
        });
        self.remote.waits = pending;
        self.remote.wake(cx);
        results
    }
    pub(crate) fn browser_call(&mut self, cx: &mut Cx, call: &ServiceCall) -> Option<ToolResult> {
        let args = match Args::parse(call) {
            Ok(a) => a,
            Err(r) => return Some(r),
        };
        match self.dispatch(cx, call, &args) {
            Ok(reply) => reply,
            Err(error) => Some(ToolResult::refused(&call.call_id, error)),
        }
    }

    fn tab_json(&self, index: usize) -> Value {
        let tab = &self.tabs.tabs[index];
        obj(vec![
            ("untrusted_content", Value::Bool(true)),
            ("index", integer(index as u64)),
            ("tab_id", integer(tab.id.0)),
            ("url", s(scrub_url_str(&tab.url, 512))),
            ("title", s(sanitize_untrusted(&tab.display_title(), 256))),
            ("active", Value::Bool(self.active_id() == Some(tab.id))),
            ("loading", Value::Bool(tab.loading)),
            ("can_go_back", Value::Bool(tab.can_go_back)),
            ("can_go_forward", Value::Bool(tab.can_go_forward)),
            ("engine", s(if self.native.is_some() { "Native" } else { "CEF" })),
        ])
    }

    fn dispatch(&mut self, cx: &mut Cx, call: &ServiceCall, args: &Args) -> Result<Option<ToolResult>, String> {
        let id = call.call_id.as_str();
        let tool = call.tool.as_str();
        let active = self.active_id();
        if tool == "tabs" {
            let text = self
                .tabs
                .tabs
                .iter()
                .map(|t| {
                    format!(
                        "{}{} — {}",
                        if Some(t.id) == active { "[active] " } else { "         " },
                        sanitize_untrusted(&t.display_title(), 256),
                        scrub_url_str(&t.url, 512)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let tabs = Value::Arr((0..self.tab_count()).map(|i| self.tab_json(i)).collect());
            return Ok(Some(
                ToolResult::ok(
                    id,
                    if text.is_empty() {
                        "no tabs open".into()
                    } else {
                        format!("<<<UNTRUSTED_WEB_PAGE_DATA>>>\n{text}\n<<<END_UNTRUSTED_WEB_PAGE_DATA>>>")
                    },
                    format!("{} tabs", self.tab_count()),
                )
                .with_data(tabs.to_json()),
            ));
        }
        if matches!(tool, "navigate" | "new_tab") {
            let url = args.required("url")?;
            if !ai::allowed_url(url) {
                return Ok(Some(tool_error(
                    id,
                    &AiActionError::NavigationDisallowed {
                        url: scrub_url_str(url, 512),
                        reason: "expected HTTP(S) or about:blank".into(),
                    },
                )));
            }
            if tool == "new_tab" {
                let tab = self.new_tab(cx, url, args.flag("activate", true));
                let data = self.tab_json(self.tabs.index_of(tab).unwrap());
                return Ok(Some(
                    ToolResult::ok(id, format!("opened a new tab at {}", scrub_url_str(url, 512)), "navigating")
                        .with_data(data.to_json()),
                ));
            }
        }
        let Some(tab) = active else {
            return Ok(Some(ToolResult::unavailable(id, "there is no active browser tab")));
        };
        match tool {
            "page" => {
                let t = self.tabs.index_of(tab).unwrap();
                let state = self.native.as_ref().map(|n| n.query_tab(tab, SiteQuery::A11yPageState, PAGE_TIMEOUT));
                let data = match state {
                    Some(Ok(SiteReply::A11yPageState(state))) => page_json(&state),
                    _ => self.tab_json(t),
                };
                let title = data.get("title").and_then(Value::as_str).unwrap_or("");
                let url = data.get("url").and_then(Value::as_str).unwrap_or("");
                return Ok(Some(ToolResult::ok(id,format!("<<<UNTRUSTED_WEB_PAGE_DATA>>>\ntitle: {title}\nurl: {url}\n<<<END_UNTRUSTED_WEB_PAGE_DATA>>>"),title).with_data(data.to_json())));
            }
            "switch_tab" => {
                let index = match (args.uint("tab_id"), args.uint("index")) {
                    (Some(tab), None) => self.tabs.index_of(TabId(tab)),
                    (None, Some(i)) => usize::try_from(i).ok().filter(|i| *i < self.tab_count()),
                    _ => return Err("provide a tab_id or an index".into()),
                };
                let Some(i) = index else { return Ok(Some(ToolResult::failed(id, "no such tab"))) };
                self.activate_index(cx, i);
                return Ok(Some(ok(id, self.tab_json(i), "tab activated")));
            }
            "close_tab" => {
                let closing = args.uint("tab_id").map(TabId).unwrap_or(tab);
                if self.tabs.index_of(closing).is_none() {
                    return Ok(Some(ToolResult::failed(id, "no such tab")));
                }
                self.close_tab(cx, closing);
                return Ok(Some(ok(
                    id,
                    obj(vec![("closed", integer(closing.0)), ("active", optional(self.active_id(), |t| integer(t.0)))]),
                    "tab closed",
                )));
            }
            "history" => {
                match args.required("op")? {
                    "back" => self.go_back(cx),
                    "forward" => self.go_forward(cx),
                    "stop" => self.stop(cx),
                    _ => self.reload(cx),
                }
                return Ok(Some(ok(id, self.tab_json(self.tabs.index_of(tab).unwrap()), "history updated")));
            }
            "navigate" => {
                if args.flag("wait_settled", false) && self.native.is_none() {
                    return Ok(Some(ToolResult::unavailable(id, NATIVE_REQUIRED)));
                }
                let url = args.required("url")?;
                self.navigate(cx, url);
                if !args.flag("wait_settled", false) {
                    return Ok(Some(ToolResult::ok(
                        id,
                        format!("navigating to {}", scrub_url_str(url, 512)),
                        "navigating",
                    )));
                }
            }
            _ => {}
        }
        // Validate semantic argument combinations before checking engine availability.
        let filter = if tool == "snapshot" { args.filter()? } else { WebA11yFilter::default() };
        let last = self.native.as_ref().and_then(|n| n.tool_snapshot(tab));
        let actions = match tool {
            "act" => vec![parse_action(&args.0, last)?],
            "batch" => args
                .0
                .get("actions")
                .unwrap()
                .as_arr()
                .unwrap()
                .iter()
                .map(|v| parse_action(v, last))
                .collect::<Result<_, _>>()?,
            _ => Vec::new(),
        };
        let wait = matches!(tool, "wait" | "navigate").then(|| args.wait()).transpose()?;
        let scale = args.number("scale").unwrap_or(1.);
        if scale <= 0. {
            return Err("scale must be positive".into());
        }
        let min_level: u8 = args.uint("min_level").unwrap_or(0).try_into().map_err(|_| "invalid min_level")?;
        if tool == "screenshot" {
            let som = args.flag("som", false);
            if self.native.is_none() {
                if som {
                    return Ok(Some(ToolResult::unavailable(id, NATIVE_REQUIRED)));
                }
                if !self.has_cef_frame() {
                    return Ok(Some(ToolResult::unavailable(id, "no active page frame")));
                }
                self.redraw(cx);
            } else {
                self.native_surface.redraw(cx);
            }
            let interactive = args.flag("interactive_only", true);
            let (snapshot, placement) = self.native.as_mut().map(|native| {
                let filter = WebA11yFilter { viewport_only: true, interactive_only: interactive, ..Default::default() };
                let snap = match native.query_tab(tab, SiteQuery::A11ySnapshot { filter }, PAGE_TIMEOUT) {
                    Ok(SiteReply::A11ySnapshot(snap)) => {
                        native.remember_snapshot(tab, snap.snapshot_id);
                        Some(snap)
                    }
                    _ => None,
                };
                let placement = native.tabs.get(&tab).map(|t| (t.wire_id, t.latest_frame.as_ref().map_or(0, |f| f.nav_epoch)));
                (snap, placement)
            }).unwrap_or((None, None));
            self.remote.captures.queue(CaptureRequest { id: id.into(), tab, placement, scale, som, interactive, snapshot });
            self.remote.wake(cx);
            return Ok(None);
        }
        let Some(native) = &mut self.native else {
            return Ok(Some(ToolResult::unavailable(id, NATIVE_REQUIRED)));
        };
        if let Some((condition, options)) = wait {
            self.remote.waits.push(Wait { id: id.into(), tab, condition, options, start: Instant::now(), quiet: None });
            self.remote.wake(cx);
            return Ok(None);
        }
        let limit = args.uint("limit").unwrap_or(50) as usize;
        let result = match tool {
            "snapshot" => {
                let diff = args.flag("diff", false);
                let since = args.uint("since_snapshot_id").or(last);
                let query = if diff { SiteQuery::A11yDiff { since_snapshot_id: since, filter } } else { SiteQuery::A11ySnapshot { filter } };
                let (snapshot, compact, json) = match ask(native, id, tab, query) {
                    Ok(SiteReply::A11yDiff(d)) => (d.snapshot_id, format_diff_compact(&d), format_diff_json(&d)),
                    Ok(SiteReply::A11ySnapshot(snap)) => (snap.snapshot_id, format_snapshot_compact(&snap), format_snapshot_json(&snap)),
                    Ok(_) => return Err("unexpected page reply".into()),
                    Err(busy) => return Ok(Some(busy)),
                };
                native.remember_snapshot(tab, snapshot);
                let text = if args.string("format") == Some("json") { json.clone() } else { compact };
                ToolResult::ok(id, text, "page accessibility").with_data(json)
            }
            "act" | "batch" => {
                let query = SiteQuery::A11yExecuteBatch { actions, stop_on_error: args.flag("stop_on_error", true),
                    stop_on_navigation: args.flag("stop_on_navigation", true), return_diff: false };
                let mut batch = match native.query_tab_now(cx, &mut self.native_surface, tab, query, PAGE_TIMEOUT) {
                    Ok(SiteReply::A11yExecuteBatch(batch)) => batch,
                    Ok(_) => return Err("unexpected page reply".into()),
                    Err(e) => return Ok(Some(ToolResult::unavailable(id, e.to_string()))),
                };
                if args.flag("return_diff", false) {
                    let query = SiteQuery::A11yDiff { since_snapshot_id: last, filter: WebA11yFilter::default() };
                    if let Ok(SiteReply::A11yDiff(diff)) = native.query_tab(tab, query, PAGE_TIMEOUT) { batch.diff = Some(diff); }
                }
                if let Some(diff) = &batch.diff {
                    native.remember_snapshot(tab, diff.snapshot_id);
                }
                native.invalidate_parts(tab);
                self.native_surface.redraw(cx);
                self.after_native(cx);
                batch_reply(id, &batch, tool == "act")
            }
            "network_tail" => {
                let query = SiteQuery::A11yNetworkTail { limit, only_errors: args.flag("only_errors", false), since_id: args.uint("since_id") };
                let rows = match ask(native, id, tab, query) {
                    Ok(SiteReply::A11yNetworkTail(rows)) => rows,
                    Ok(_) => return Err("unexpected page reply".into()),
                    Err(busy) => return Ok(Some(busy)),
                };
                let values = rows
                    .into_iter()
                    .map(|e| {
                        obj(vec![
                            ("id", integer(e.id)),
                            ("url", s(e.url)),
                            ("method", s(e.method)),
                            ("resource_kind", s(e.resource_kind)),
                            ("status", optional(e.status, |n| integer(n.into()))),
                            ("mime", s(e.mime)),
                            ("bytes", integer(e.bytes as u64)),
                            ("duration_ms", integer(e.duration_ms)),
                            ("error", optional(e.error, s)),
                        ])
                    })
                    .collect();
                tail_reply(id, values, "network")
            }
            "console_tail" => {
                let since = args.uint("since_seq").unwrap_or(0);
                let (_, rows) = native.console(tab).unwrap();
                let mut values = rows
                    .iter()
                    .rev()
                    .filter(|e| e.from_page && e.level >= min_level && e.seq > since)
                    .take(limit)
                    .map(|e| {
                        obj(vec![
                            ("seq", integer(e.seq)),
                            ("level", integer(e.level.into())),
                            ("text", s(sanitize_untrusted(&e.text, 2048))),
                        ])
                    })
                    .collect::<Vec<_>>();
                values.reverse();
                tail_reply(id, values, "console")
            }
            "som_overlay" => {
                self.remote.overlay = args.flag("enabled", false);
                if !self.remote.overlay {
                    self.remote.marks = None;
                }
                self.native_surface.redraw(cx);
                ok(id, obj(vec![("enabled", Value::Bool(self.remote.overlay))]), "overlay updated")
            }

            _ => return Err("unknown browser tool".into()),
        };
        Ok(Some(result))
    }
}
fn map_web_role(role: WebA11yRole) -> (ax::Role, Option<&'static str>) {
    use ax::Role;
    use WebA11yRole as W;
    match role {
        W::Generic => (Role::Generic, None),
        W::Document => (Role::Document, None),
        W::Group => (Role::Group, None),
        W::Region => (Role::Pane, Some("region")),
        W::Main => (Role::Main, None),
        W::Navigation => (Role::Navigation, None),
        W::Banner => (Role::Header, None),
        W::ContentInfo => (Role::Footer, None),
        W::Complementary => (Role::Pane, Some("complementary")),
        W::Search => (Role::Form, Some("search")),
        W::Form => (Role::Form, None),
        W::Article => (Role::Document, Some("article")),
        W::Figure => (Role::Figure, None),
        W::Heading => (Role::Heading, None),
        W::Paragraph => (Role::Paragraph, None),
        W::StaticText => (Role::StaticText, None),
        W::List => (Role::List, None),
        W::ListItem => (Role::ListItem, None),
        W::Table => (Role::Table, None),
        W::Row => (Role::Row, None),
        W::Cell => (Role::Cell, None),
        W::ColumnHeader => (Role::ColumnHeader, None),
        W::RowHeader => (Role::RowHeader, None),
        W::Grid => (Role::Grid, None),
        W::Tree => (Role::Tree, None),
        W::TreeItem => (Role::TreeItem, None),
        W::Separator => (Role::Separator, None),
        W::Note => (Role::Note, None),
        W::Toolbar => (Role::Toolbar, None),
        W::Status => (Role::Status, None),
        W::Alert => (Role::Alert, None),
        W::Log => (Role::Log, None),
        W::Timer => (Role::Timer, None),
        W::Tooltip => (Role::Tooltip, None),
        W::Dialog => (Role::Dialog, None),
        W::AlertDialog => (Role::AlertDialog, None),
        W::Button => (Role::Button, None),
        W::ToggleButton => (Role::ToggleButton, None),
        W::Link => (Role::Link, None),
        W::TextBox => (Role::TextField, None),
        W::SearchBox => (Role::SearchField, None),
        W::PasswordBox => (Role::PasswordField, None),
        W::TextArea => (Role::TextArea, None),
        W::CheckBox => (Role::CheckBox, None),
        W::Radio => (Role::Radio, None),
        W::RadioGroup => (Role::RadioGroup, None),
        W::Switch => (Role::Switch, None),
        W::ComboBox => (Role::ComboBox, None),
        W::ListBox => (Role::ListBox, None),
        W::Option => (Role::Option, None),
        W::Menu => (Role::Menu, None),
        W::MenuBar => (Role::MenuBar, None),
        W::MenuItem => (Role::MenuItem, None),
        W::MenuItemCheckBox => (Role::MenuItemCheck, None),
        W::MenuItemRadio => (Role::MenuItemRadio, None),
        W::TabList => (Role::TabList, None),
        W::Tab => (Role::Tab, None),
        W::TabPanel => (Role::TabPanel, None),
        W::Slider => (Role::Slider, None),
        W::SpinButton => (Role::SpinButton, None),
        W::ProgressBar => (Role::Progress, None),
        W::Meter => (Role::Meter, None),
        W::DisclosureButton => (Role::DisclosureButton, None),
        W::ColorWell => (Role::ColorWell, None),
        W::FileUpload => (Role::Button, Some("file upload")),
        W::Img => (Role::Image, None),
        W::Canvas => (Role::Canvas, None),
        W::Video => (Role::Video, None),
        W::Audio => (Role::Audio, None),
        W::Iframe => (Role::Document, Some("iframe")),
    }
}

fn os_node(n: &WebA11yNode, origin: Vec2d) -> ax::Node {
    use ax::{Actions as A, States as S};
    use WebA11yStates as W;
    let (role, role_description) = map_web_role(n.role);
    let mut states = S::empty();
    for (from, to) in [
        (W::FOCUSABLE, S::FOCUSABLE),
        (W::FOCUSED, S::FOCUSED),
        (W::DISABLED, S::DISABLED),
        (W::SELECTED, S::SELECTED),
        (W::EXPANDED, S::EXPANDED),
        (W::COLLAPSED, S::COLLAPSED),
        (W::PRESSED, S::PRESSED),
        (W::READ_ONLY, S::READ_ONLY),
        (W::REQUIRED, S::REQUIRED),
        (W::INVALID, S::INVALID),
        (W::BUSY, S::BUSY),
        (W::MODAL, S::MODAL),
        (W::EDITABLE, S::EDITABLE),
        (W::MULTILINE, S::MULTILINE),
        (W::PROTECTED, S::PROTECTED),
        (W::VISITED, S::VISITED),
        (W::OFFSCREEN, S::OFFSCREEN),
        (W::MULTISELECT, S::MULTISELECTABLE),
        (W::HAS_POPUP, S::HAS_POPUP),
        (W::CURRENT, S::ACTIVE),
    ] {
        states.set(to, n.states.contains(from));
    }
    let mut actions = A::SCROLL_INTO_VIEW;
    if n.ref_id.is_some() {
        actions.set(A::FOCUS, n.states.contains(W::FOCUSABLE));
        actions.set(
            A::PRESS,
            (n.role.is_interactive() || n.states.contains(W::CLICKABLE)) && !n.states.contains(W::OCCLUDED),
        );
        actions.set(A::SCROLL, n.states.contains(W::SCROLLABLE));
        actions.set(A::TOGGLE, n.toggle != WebA11yToggle::None);
        actions.set(A::SELECT, matches!(n.role, WebA11yRole::Option | WebA11yRole::Tab | WebA11yRole::Radio));
        if n.states.contains(W::EDITABLE) || n.role.is_text_input() {
            actions.insert(A::SET_VALUE | A::REPLACE_TEXT);
        }
        if n.range.is_some() && matches!(n.role, WebA11yRole::Slider | WebA11yRole::SpinButton) {
            actions.insert(A::SET_VALUE | A::INCREMENT | A::DECREMENT);
        }
    }
    let b = n.clipped_bounds;
    ax::Node {
        role,
        role_description: role_description.unwrap_or_default().into(),
        name: n.name.clone(),
        description: n.description.clone(),
        value: if states.contains(S::PROTECTED) && !n.value.is_empty() {
            "••••".into()
        } else {
            n.value.clone()
        },
        states,
        actions,
        bounds: if states.contains(S::OFFSCREEN) {
            ax::Rect::default()
        } else {
            ax::Rect { x: origin.x as f32 + b.x, y: origin.y as f32 + b.y, w: b.width, h: b.height }
        },
        placeholder: n.placeholder.clone(),
        level: n.level.into(),
        toggle: ax::Toggle::from_u8(n.toggle as u8),
        live: ax::Live::from_u8(n.live as u8),
        range: n.range.map(|r| ax::RangeValue { min: r.min, max: r.max, now: r.now, step: r.step }),
        ..Default::default()
    }
}

impl WebView {
    pub(crate) fn publish_parts(&self, cx: &Cx, lookup: Option<&SemanticLookup>, out: &mut Vec<Part>) {
        if !cx.a11y.on {
            return;
        }
        let Some(snap) = self.native.as_ref().and_then(NativeBackend::os_snapshot) else { return };
        let origin = self.native_surface.area().rect(cx).pos;
        let mut visible = 0;
        for n in &snap.nodes {
            if lookup.is_none() {
                if visible == 1024 {
                    break;
                }
                if n.states.contains(WebA11yStates::OFFSCREEN) {
                    continue;
                }
            }
            if matches!(lookup,Some(SemanticLookup::Key(key)) if *key != n.stable_key) {
                continue;
            }
            let node = os_node(n, origin);
            if matches!(lookup,Some(SemanticLookup::Terms(q)) if !q.matches(&node)) {
                continue;
            }
            out.push((n.stable_key, n.parent_key, node));
            visible += 1;
        }
    }

    pub(crate) fn handle_web_action(&mut self, cx: &mut Cx, key: u64, req: &ax::ActionRequest) -> ax::ActionResult {
        use ax::ActionResult as R;
        let Some(tab) = self.active_id() else { return R::NoSuchNode };
        let Some(native) = &mut self.native else { return R::Unsupported };
        // Service snapshots can evict an older OS snapshot from the session's ref table.
        if native.os_snapshot().zip(native.tool_snapshot(tab)).is_some_and(|(os, tool)| os.snapshot_id < tool) {
            native.invalidate_parts(tab);
        }
        native.prepare_parts_now(cx, &mut self.native_surface);
        let doc_now = match native.query_tab(tab, SiteQuery::A11yPageState, PAGE_TIMEOUT) {
            Ok(SiteReply::A11yPageState(state)) => Some(state.doc_id),
            _ => None,
        };
        let Some(snap) = native.os_snapshot() else { return R::NoSuchNode };
        if (snap.doc_id & u64::from(u32::MAX)) != key >> 32 || doc_now != Some(snap.doc_id) {
            return R::NoSuchNode;
        }
        let Some(node) = snap.nodes.iter().find(|n| n.stable_key == key) else { return R::NoSuchNode };
        let result = if let (ax::Actions::REPLACE_TEXT, ax::ActionArg::Replace(start, end, replacement)) =
            (req.action, &req.arg)
        {
            let Some(ref_id) = node.ref_id else { return R::Unsupported };
            let target = AiLocator::Ref { ref_id, snapshot_id: Some(snap.snapshot_id) };
            let stable_key = node.stable_key;
            let edit = Edit { target, ref_id, stable_key, range: *start as usize..*end as usize };
            replace_range(native, cx, &mut self.native_surface, tab, edit, replacement)
        } else {
            let Some(action) = part_action(node, snap, req) else { return R::Unsupported };
            execute(native, cx, &mut self.native_surface, tab, action)
        };
        if matches!(result, Some(Ok(_))) {
            native.invalidate_parts(tab);
            self.native_surface.redraw(cx);
        }
        self.after_native(cx);
        match result {
            Some(Ok(_)) => R::Handled,
            None => R::NoSuchNode,
            Some(Err(e)) => match e {
                AiActionError::CaptchaDetected { .. } | AiActionError::PermissionRequiresHuman { .. } => {
                    cx.refuse_injected_input(&e.to_string());
                    R::Disabled
                }
                AiActionError::ElementDisabled { .. }
                | AiActionError::ElementNotEditable { .. }
                | AiActionError::ElementOccluded { .. } => R::Disabled,
                AiActionError::StaleElementRef { .. } | AiActionError::ElementNotFound { .. } => R::NoSuchNode,
                AiActionError::InvalidLocator { .. }
                | AiActionError::InvalidArgument { .. }
                | AiActionError::NavigationDisallowed { .. }
                | AiActionError::UnsupportedEngine { .. } => R::Unsupported,
            },
        }
    }
}

/// A bounded page query for a tool call; a page that cannot answer in time
/// becomes the call's `unavailable` result instead of stalling the UI.
fn ask(native: &NativeBackend, id: &str, tab: TabId, query: SiteQuery) -> Result<SiteReply, ToolResult> {
    native.query_tab(tab, query, PAGE_TIMEOUT).map_err(|e| ToolResult::unavailable(id, e.to_string()))
}

type ActionReply = Option<Result<AiActionResult, AiActionError>>;

/// One accessibility action; `None` when the page did not answer in time.
fn execute(native: &mut NativeBackend, cx: &mut Cx, surface: &mut WebSurface, tab: TabId, action: AiBrowserAction) -> ActionReply {
    match native.query_tab_now(cx, surface, tab, SiteQuery::A11yExecute { action }, PAGE_TIMEOUT) {
        Ok(SiteReply::A11yExecute(result)) => Some(result),
        _ => None,
    }
}

struct Edit {
    target: AiLocator,
    ref_id: WebA11yRef,
    stable_key: u64,
    range: std::ops::Range<usize>,
}

/// OS byte ranges address the editable text. Accessible names and values are
/// sanitized and bounded, so rebuilding from the published value could erase a suffix.
/// The focused value comes from the frame the page committed after the focus.
fn replace_range(native: &mut NativeBackend, cx: &mut Cx, surface: &mut WebSurface, tab: TabId, edit: Edit,
    replacement: &str) -> ActionReply {
    let Edit { target, ref_id, stable_key, range } = edit;
    let focus = match execute(native, cx, surface, tab, AiBrowserAction::Focus { target: target.clone() })? {
        Ok(focus) => focus,
        Err(e) => return Some(Err(e)),
    };
    let unsupported = |detail: &str| Some(Err(AiActionError::InvalidArgument { detail: detail.into() }));
    let active = match native.query_tab(tab, SiteQuery::A11yPageState, PAGE_TIMEOUT) {
        Ok(SiteReply::A11yPageState(state)) => state.active_element_ref,
        _ => return None,
    };
    if focus.navigated || active != Some(ref_id) {
        return unsupported("editable field lost focus");
    }
    let text = {
        let frame = native.latest_frame(tab);
        let mut values = frame.into_iter().flat_map(|f| &f.display_list.items).filter_map(|item| match item {
            wt::DisplayItem::FormControl {
                kind: wt::FormControlKind::TextInput { focused: true, password: false, value, .. },
                ..
            } => Some(value),
            _ => None,
        });
        let Some(value) = values.next() else {
            return unsupported("field does not expose a plain editable range");
        };
        if values.next().is_some() || value.get(range.clone()).is_none() {
            return unsupported("invalid editable byte range");
        }
        let mut text = value.clone();
        text.replace_range(range, replacement);
        text
    };
    // Focus can change the DOM generation, including through a focus event listener.
    // Only resume the edit on the same connected control in the same document.
    let target = if focus.dom_generation_after != focus.dom_generation_before {
        let filter = WebA11yFilter { root: Some(target.clone()), ..Default::default() };
        let Ok(SiteReply::A11ySnapshot(fresh)) = native.query_tab(tab, SiteQuery::A11ySnapshot { filter }, PAGE_TIMEOUT) else {
            return None;
        };
        if !fresh.nodes.iter().any(|n| {
            n.stable_key == stable_key && n.ref_id == Some(ref_id) && n.states.contains(WebA11yStates::FOCUSED)
        }) {
            return unsupported("editable field changed during focus");
        }
        AiLocator::Ref { ref_id, snapshot_id: Some(fresh.snapshot_id) }
    } else {
        target
    };
    execute(native, cx, surface, tab, AiBrowserAction::ClearAndFill { target, text, submit: false })
}

fn part_action(n: &WebA11yNode, snap: &WebA11ySnapshot, req: &ax::ActionRequest) -> Option<AiBrowserAction> {
    use ax::{ActionArg as Arg, Actions as A};
    let target = if let Some(ref_id) = n.ref_id {
        AiLocator::Ref { ref_id, snapshot_id: Some(snap.snapshot_id) }
    } else if req.action == A::SCROLL_INTO_VIEW {
        // The ARIA resolver walks the same full snapshot in document order. Static
        // content has no tool ref, and repeated headings still need distinct targets.
        let nth = snap
            .nodes
            .iter()
            .take_while(|row| row.stable_key != n.stable_key)
            .filter(|row| row.role == n.role && row.name.eq_ignore_ascii_case(&n.name))
            .count();
        AiLocator::Aria { role: Some(n.role), name: Some(n.name.clone()), name_contains: None, nth }
    } else {
        return None;
    };
    Some(match (req.action, &req.arg) {
        (A::PRESS | A::SELECT, _) => AiBrowserAction::Click { target, button: 0 },
        (A::TOGGLE, _) => AiBrowserAction::SetChecked { target, checked: n.toggle != WebA11yToggle::On },
        (A::FOCUS, _) => AiBrowserAction::Focus { target },
        (A::SET_VALUE | A::REPLACE_TEXT, Arg::Text(text)) => {
            AiBrowserAction::ClearAndFill { target, text: text.clone(), submit: false }
        }
        (A::SET_VALUE, Arg::Number(value)) => AiBrowserAction::SetRangeValue { target, value: *value },
        (A::INCREMENT | A::DECREMENT, _) => {
            let r = n.range?;
            let step = if r.step > 0. { r.step } else { 1. };
            let value = if req.action == A::INCREMENT { r.now + step } else { r.now - step };
            AiBrowserAction::SetRangeValue { target, value }
        }
        (A::SCROLL_INTO_VIEW, _) => AiBrowserAction::ScrollIntoView { target, align: AiScrollAlign::Nearest },
        (A::SCROLL, Arg::Scroll(dx, dy)) => AiBrowserAction::ScrollBy { target: Some(target), dx: *dx, dy: *dy },
        _ => return None,
    })
}

fn install() {
    use makepad_platform::remote::{register_app_command as act, register_app_query as read};
    read("browser_state", "", "Active page state", |_| "", inspect);
    read("browser_tabs", "", "List browser tabs", |_| "", inspect);
    read(
        "browser_snapshot",
        "[compact=1] [diff=1] [since=N] [interactive=1] [viewport=1] [max_nodes=N]",
        "Accessible page snapshot",
        |_| r#""compact":{"type":"boolean"},"diff":{"type":"boolean"},"since":{"type":"integer"},"interactive":{"type":"boolean"},"viewport":{"type":"boolean"},"max_nodes":{"type":"integer"}"#,
        inspect,
    );
    read(
        "browser_console",
        "[limit=N] [min_level=N] [since=N]",
        "Recent console messages",
        |_| r#""limit":{"type":"integer"},"min_level":{"type":"integer"},"since":{"type":"integer"}"#,
        inspect,
    );
    read(
        "browser_network",
        "[limit=N] [errors=1] [since=N]",
        "Recent requests",
        |_| r#""limit":{"type":"integer"},"errors":{"type":"boolean"},"since":{"type":"integer"}"#,
        inspect,
    );
    act(
        "browser_act",
        "op=click|fill|type|key|select|check|hover|focus|scroll [ref=@eN] [css=...]",
        "Perform a semantic action",
        |_| r#""op":{"type":"string"},"ref":{"type":"string"},"css":{"type":"string"},"text":{"type":"string"},"value":{"type":"string"},"key":{"type":"string"},"checked":{"type":"boolean"},"submit":{"type":"boolean"}"#,
        inspect,
    );
    act(
        "browser_nav",
        "op=go|back|forward|reload|stop|new_tab|switch_tab|close_tab [url=...] [tab=N]",
        "Tab navigation",
        |_| r#""op":{"type":"string"},"url":{"type":"string"},"tab":{"type":"integer"}"#,
        inspect,
    );
    act("browser_som", "on=0|1", "Show or hide page badges", |_| r#""on":{"type":"boolean"}"#, inspect);
}

fn inspect(cx: &mut Cx, words: &[String], args: &[(String, String)]) -> Vec<String> {
    let result = match cli_call(words.first().map_or("", String::as_str), args) {
        Err(e) => ToolResult::refused("cmd", e),
        Ok(call) => {
            let tree = cx.widget_tree();
            let widget = tree.find_within(tree.root_uid(), ids!(webview));
            let result = widget.borrow_mut::<WebView>().and_then(|mut v| v.browser_call(cx, &call));
            result.unwrap_or_else(|| ToolResult::unavailable("cmd", "browser is not ready"))
        }
    };
    if result.outcome.is_ok() {
        if result.data.is_empty() {
            vec![obj(vec![("ok", Value::Bool(true)), ("text", s(result.text))]).to_json()]
        } else if words.first().is_some_and(|w| w == "browser_snapshot") {
            vec![result.text]
        } else {
            vec![result.data]
        }
    } else {
        vec![obj(vec![("err", s(result.text)), ("outcome", s(result.outcome.slug()))]).to_json()]
    }
}
