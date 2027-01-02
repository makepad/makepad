//! Browser service calls, pending replies, and the native document's OS semantics. A page answers
//! in its own time: a call goes on from each answer, and one without any ends after `ANSWER_TIME`.
#![forbid(unsafe_code)]

use crate::{
    ai::{self, batch_reply, cli_call, integer, ok, optional, page_json, tail_reply, Args},
    history_store::{private_text, private_url},
    native_backend::NativeBackend,
    som_overlay::{self, CaptureRequest, Captures},
    tabs::{Tab, TabId},
    webview::WebView,
    App,
};
use makepad_ai_services::{
    port::{AiServicePort, PortEvent},
    wire::{ServiceCall, ToolResult},
};
use makepad_strict_json::{obj, s, Value};
use makepad_web_agent::{mcp::{action_description, grant_description, Grant}, EgressPolicy, WaitCondition};
use makepad_web_agent::webmcp::{checked_arguments, clean_outcome, WebMcpRegistry, WebMcpTool};
use makepad_web_renderer::wt::webmcp::{WebMcpInvocation, WebMcpOutcome};
use makepad_web_renderer::{wt::{self, WebA11yWindow}, DisplayListPainter, WebSurface};
use makepad_web_runtime::*;
use makepad_widgets::{makepad_platform::a11y_tree as ax, *};
use std::cell::Cell;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

const NATIVE_REQUIRED: &str = "DOM accessibility and semantic actions require the native pure-Rust engine (--native)";
/// How long a call waits for one answer of the page.
const ANSWER_TIME: Duration = Duration::from_secs(10);
/// How long the remote endpoint can fetch an answer that came later.
const KEEP_TIME: Duration = Duration::from_secs(60);
/// Maximum uncollected remote command results retained before oldest-first eviction.
const MAX_KEPT_RESULTS: usize = 64;
/// Starts the ids of the remote endpoint's calls; the AI port never hears of those.
const COMMAND: &str = "remote:";
const PRIVATE: &str = "Close private sign-in tabs to use browser tools";
const CHANGED: &str = "The browser target changed. Request the action again.";
type Part = (u64, Option<u64>, ax::Node);

/// Site answers can run before the chrome gets its TabsChanged notification.
pub(crate) fn private_tab(tab: &Tab, native: Option<&NativeBackend>) -> bool {
    private_url(&tab.url) || private_url(&tab.initial_url) || private_text(&tab.title)
        || native.and_then(|n| n.tabs.get(&tab.id)).is_some_and(|t|
            private_url(&t.intended_url) || private_url(&t.chrome.url) || private_text(&t.chrome.title)
                || t.history.current().is_some_and(|entry| private_url(&entry.url)))
}

/// Placement changes and same-site document replacements both retire outstanding calls.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Document {
    tab: TabId,
    generation: u64,
    placement: Option<(u64, u64, u64)>,
    // document.open() can replace a document without a history traversal.
    incarnation: Option<u64>,
}

impl Document {
    fn same_command(self, other: Self) -> bool {
        self.tab == other.tab && self.generation == other.generation
            && matches!((self.placement, other.placement), (Some((a, b, _)), Some((x, y, _))) if (a, b) == (x, y))
    }

    fn of(tab: &Tab, native: Option<&NativeBackend>) -> Self {
        let placed = native.and_then(|n| n.tabs.get(&tab.id));
        Self {
            tab: tab.id,
            generation: placed.map_or(tab.navigation, |t| t.navigation).generation,
            incarnation: placed.and_then(|t| t.latest_frame.as_ref().map(|f| f.doc_incarnation)),
            placement: placed.map(|t| (t.wire_id, t.navigation_command_seq,
                t.history.current().map_or(t.documents, |entry| entry.document)
                    .max(t.latest_frame.as_ref().map_or(0, |f| f.nav_epoch)))),
        }
    }
}

/// The ticket owns one immutable request. No argument, caller token or page reply is a grant.
struct Approval {
    ticket: std::sync::Arc<u64>,
    id: String,
    tool: String,
    args: Args,
    target: Target,
    /// Of `act` and `batch`: one for each action, bound to what the person was shown.
    grants: Vec<Grant>,
}

type Run = ai::Run<Observation>;

/// The first two replies arrive on the same ordered tab link as the authorization check.
struct Observation {
    approved: Target,
    before_url: String,
    snapshot: Rc<Cell<Option<u64>>>,
    network: Rc<Cell<Option<Option<u64>>>>,
    console: u64,
    tabs: std::collections::HashSet<TabId>,
    webmcp: Option<WebMcpOutcome>,
}

#[derive(PartialEq)]
struct Target {
    source: Document,
    destination: Document,
    url: String,
    snapshot: Option<u64>,
    page: Option<PageRevision>,
    webmcp: Option<WebMcpTool>,
}

#[derive(PartialEq)]
struct PageRevision {
    document: u64,
    generation: u64,
    focus: Option<WebA11yRef>,
}

fn page_revision(id: &str, reply: Result<SiteReply, SiteError>) -> Result<PageRevision, ToolResult> {
    let Ok(SiteReply::A11yPageState(state)) = reply else { return Err(no_answer(id, reply)) };
    if private_url(&state.url) || private_text(&state.title) { return Err(ToolResult::refused(id, PRIVATE)); }
    Ok(PageRevision { document: state.doc_id, generation: state.dom_generation, focus: state.active_element_ref })
}

/// A tool call waiting for an answer of the page, and how it goes on: with its result, or with
/// another question.
struct Asked {
    question: u64,
    webmcp: Option<(TabId, u64)>,
    id: String,
    at: Instant,
    then: Box<dyn FnOnce(&mut WebView, &mut Cx, &str, Result<SiteReply, SiteError>) -> Option<ToolResult>>,
}

/// What a call says when the page gave nothing it can use.
fn no_answer(id: &str, reply: Result<SiteReply, SiteError>) -> ToolResult {
    ToolResult::unavailable(id, reply.map_or_else(|e| e.to_string(), |_| "unexpected page reply".into()))
}

type Wait = ai::Wait<TabId, Run>;

#[derive(Default)]
pub struct RemoteState {
    document: Option<Document>,
    webmcp: WebMcpRegistry,
    webmcp_broker: CapabilityBroker,
    webmcp_watch: Vec<String>,
    webmcp_dirty: bool,
    /// Only this call can observe the commit of the navigation it issued.
    navigation: Option<(String, String)>,
    approvals: Vec<Approval>,
    capturing: Vec<String>,
    pub overlay: bool,
    marks: Option<(TabId, u64, u64, u32, u32, Vec<som_overlay::Badge>)>,
    waits: Vec<Wait>,
    asked: Vec<Asked>,
    /// Results that came after their call returned.
    done: Vec<(Instant, ToolResult)>,
    /// Counts the questions asked and the remote endpoint's calls.
    questions: u64,
    commands: u64,
    pub(crate) captures: Captures,
    frame: NextFrame,
    deadline: Option<(Timer, Instant)>,
}
impl RemoteState {
    fn webmcp_changed(&mut self) {
        if !self.webmcp_watch.is_empty() && !self.webmcp_dirty {
            self.webmcp_dirty = true;
            SignalToUI::set_ui_signal();
        }
    }

    pub(crate) fn pending(&self) -> bool {
        !self.waits.is_empty() || self.captures.pending()
            || self.asked.iter().any(|a| !a.id.starts_with(COMMAND))
            || self.done.iter().any(|(_, r)| !r.call_id.starts_with(COMMAND))
            || self.approvals.iter().any(|a| !a.id.starts_with(COMMAND))
    }
    fn take_done(&mut self, id: &str) -> Option<ToolResult> {
        let i = self.done.iter().position(|(_, r)| r.call_id == id)?;
        Some(self.done.remove(i).1)
    }
    fn push_done(&mut self, result: ToolResult) {
        if self.navigation.as_ref().is_some_and(|(id, _)| *id == result.call_id) { self.navigation = None; }
        let is_command = result.call_id.starts_with(COMMAND);
        if is_command {
            self.done.retain(|(at, r)| !r.call_id.starts_with(COMMAND) || at.elapsed() < KEEP_TIME);
            let kept = self.done.iter().filter(|(_, r)| r.call_id.starts_with(COMMAND)).count();
            if kept >= MAX_KEPT_RESULTS {
                if let Some(i) = self.done.iter().position(|(_, r)| r.call_id.starts_with(COMMAND)) {
                    let (_, dropped) = self.done.remove(i);
                    log!("browser: evicting uncollected remote result `{}` (cap {MAX_KEPT_RESULTS})", dropped.call_id);
                }
            }
        }
        self.done.push((Instant::now(), result));
        if !is_command {
            SignalToUI::set_ui_signal();
        }
    }
    fn wake(&mut self, cx: &mut Cx) {
        if self.captures.pending() && !cx.next_frame_is_pending(self.frame) {
            self.frame = cx.new_next_frame();
        }
        let deadline = self.waits.iter().map(Wait::deadline)
            .chain(self.asked.iter().filter(|a| !a.id.starts_with(COMMAND)).map(|a| a.at + ANSWER_TIME)).min();
        if deadline == self.deadline.map(|(_, at)| at) { return; }
        if let Some((timer, _)) = self.deadline.take() { cx.stop_timer(timer); }
        if let Some(at) = deadline {
            let delay = at.saturating_duration_since(Instant::now());
            if delay.is_zero() {
                SignalToUI::set_ui_signal();
            } else {
                self.deadline = Some((cx.start_timeout(delay.as_secs_f64()), at));
            }
        }
    }
    pub(crate) fn cancel(&mut self, cx: &mut Cx, id: &str) {
        if self.navigation.as_ref().is_some_and(|(call, _)| call == id) { self.navigation = None; }
        self.approvals.retain(|a| {
            if a.id != id { return true }
            cx.withdraw_confirmation(*a.ticket);
            false
        });
        self.webmcp_watch.retain(|call| call != id);
        self.capturing.retain(|call| call != id);
        self.waits.retain(|w| w.id != id);
        self.asked.retain(|a| a.id != id);
        self.done.retain(|(_, r)| r.call_id != id);
        self.captures.cancel(cx, id);
        self.wake(cx);
    }
    fn invalidate(&mut self, cx: &mut Cx, reason: &str, commit: Option<&str>) {
        let mut ids = std::mem::take(&mut self.capturing);
        for id in &ids { self.captures.cancel(cx, id); }
        for approval in self.approvals.drain(..) {
            cx.withdraw_confirmation(*approval.ticket);
            ids.push(approval.id);
        }
        let mut retain = |id: &str| {
            if commit == Some(id) { return true; }
            ids.push(id.to_string());
            false
        };
        self.waits.retain(|w| retain(&w.id));
        self.asked.retain(|a| retain(&a.id));
        ids.extend(self.done.drain(..).map(|(_, r)| r.call_id));
        for id in ids {
            if !id.starts_with(COMMAND) {
                self.push_done(ToolResult::refused(id, reason));
            }
        }
        self.marks = None;
        self.overlay = false;
        self.wake(cx);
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
        if let Some(port) = self.ai_port.as_mut() {
            for event in port.handle_event(cx, event) {
                self.browser_event(cx, event);
            }
        }
        // Consume cancellations first. The inspect endpoint also works without a port.
        if matches!(event, Event::Signal) {
            self.with_webview(cx, |cx, v| {
                v.confirmed_calls(cx);
                if std::mem::take(&mut v.remote.webmcp_dirty) {
                    if let Some(port) = &self.ai_port {
                        for id in &v.remote.webmcp_watch {
                            port.progress(id, "WebMcpToolsChanged", 0);
                        }
                    }
                }
            });
        }
        if self.ai_port.is_some() && self.ai_pending && matches!(event, Event::NextFrame(_) | Event::Signal | Event::Timer(_)) {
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
                let result = if call.call_id.starts_with(COMMAND) {
                    Some(ToolResult::refused(&call.call_id, "reserved browser command id"))
                } else if self.private_tabs {
                    Some(ToolResult::refused(&call.call_id, PRIVATE))
                } else {
                    self.with_webview(cx, |cx, v| v.browser_call(cx, &call))
                        .unwrap_or_else(|| Some(ToolResult::unavailable(&call.call_id, "the browser view is not ready")))
                };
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
                        v.cancel_webmcp(cx, |a| a.id == call_id);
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
    pub(crate) fn update_ai_scope(&mut self, cx: &mut Cx, private: bool) {
        let document = self.tabs.active().filter(|_| !private).map(|t| Document::of(t, self.native.as_ref()));
        if self.remote.document != document {
            // A placement can announce a new epoch after the command but before
            // the first effects reply. Keep only the approved observer, once.
            let commit = self.remote.navigation.take().filter(|(_, url)| {
                self.remote.document.zip(document).is_some_and(|(old, new)| old.same_command(new)
                    && self.native.as_ref().and_then(|n| n.tabs.get(&new.tab)).is_some_and(|t| t.url() == url))
            });
            self.cancel_webmcp(cx, |_| true);
            if let Some(old) = self.remote.document {
                self.remote.webmcp_broker.revoke_tab(BrowserContextId(0), TabHandle(old.tab.0));
            }
            self.remote.webmcp_changed();
            self.remote.document = document;
            self.remote.invalidate(cx, if private { PRIVATE } else { CHANGED }, commit.as_ref().map(|(id, _)| id.as_str()));
        }
    }

    pub(crate) fn ai_access(&mut self, cx: &mut Cx) -> bool {
        let private = self.tabs.tabs.iter().any(|t| private_tab(t, self.native.as_ref()));
        self.update_ai_scope(cx, private);
        !private
    }

    pub(crate) fn poll_remote(&mut self, cx: &mut Cx, event: &Event) -> Vec<ToolResult> {
        let due = self.remote.deadline.is_some_and(|(timer, _)| timer.is_event(event).is_some());
        if due { self.remote.deadline = None; }
        if !self.remote.pending() || !(due || matches!(event, Event::Signal) || self.remote.frame.is_event(event).is_some()) {
            return Vec::new();
        }
        // The app port runs before WebView handles this signal. Consume the site's
        // changes now so a wake cannot be lost between the sample and the deadline.
        if !self.remote.waits.is_empty() && self.native.as_mut().is_some_and(|n| n.drain_events(cx, &mut self.native_surface)) {
            self.after_native(cx);
        }
        self.ai_access(cx);
        self.end_unanswered(cx);
        let waits: Vec<_> = self.remote.waits.iter().map(|w| w.serial).collect();
        for serial in waits { self.sample_wait(cx, serial); }
        let mut results = self.remote.captures.poll(cx, self.active_id());
        self.remote.capturing.retain(|id| !results.iter().any(|r| r.call_id == *id));
        self.remote.done.retain(|(_, result)| {
            let ours = result.call_id.starts_with(COMMAND);
            if !ours { results.push(result.clone()); }
            ours
        });
        let now = Instant::now();
        let native = self.native.as_ref();
        let mut continuations = Vec::new();
        self.remote.waits.retain_mut(|w| {
            let result = if native.is_some_and(|n| n.tabs.contains_key(&w.tab)) { w.result(now) } else { Some(ToolResult::unavailable(&w.id, "tab closed")) };
            let Some(result) = result else { return true };
            if let Some(run) = w.continuation.take().filter(|_| result.outcome.is_ok()) {
                continuations.push((result.call_id, run));
            } else {
                results.push(result);
            }
            false
        });
        for (id, run) in continuations {
            if let Some(result) = self.end_run(cx, &id, run) { results.push(result); }
        }
        if self.remote.navigation.as_ref().is_some_and(|(id, _)| results.iter().any(|r| r.call_id == *id)) {
            self.remote.navigation = None;
        }
        self.remote.wake(cx);
        results
    }
    pub(crate) fn browser_call(&mut self, cx: &mut Cx, call: &ServiceCall) -> Option<ToolResult> {
        if !self.ai_access(cx) { return Some(ToolResult::refused(&call.call_id, PRIVATE)); }
        let args = match Args::parse(call) {
            Ok(a) => a,
            Err(r) => return Some(r),
        };
        let result = match call.tool.as_str() {
            "webmcp_list" | "webmcp_call" => self.webmcp_request(cx, call, args),
            "tabs" | "page" | "snapshot" | "wait" | "console_tail" | "network_tail" | "screenshot" =>
                self.dispatch(cx, &call.call_id, &call.tool, &args),
            _ => self.authorize(cx, call, args),
        };
        match result {
            Ok(reply) => reply.or_else(|| self.remote.take_done(&call.call_id)),
            Err(error) => Some(ToolResult::refused(&call.call_id, error)),
        }
    }

    pub(crate) fn webmcp_site_changed(&mut self, cx: &mut Cx, id: TabId) {
        if !self.remote.webmcp_watch.is_empty() && !self.remote.webmcp_dirty && self.active_id() == Some(id) && self.ai_access(cx) {
            self.remote.webmcp_changed();
        }
    }

    fn cancel_webmcp(&mut self, cx: &mut Cx, filter: impl Fn(&Asked) -> bool) {
        let Some(native) = &mut self.native else { return };
        for asked in &mut self.remote.asked {
            if !filter(asked) { continue; }
            if let Some((tab, call_id)) = asked.webmcp.take() {
                self.remote.webmcp_broker.revoke_tab(BrowserContextId(0), TabHandle(tab.0));
                native.send_query(cx, &mut self.native_surface, tab, 0, SiteQuery::WebMcpCancel { call_id });
            }
        }
    }

    fn webmcp_request(&mut self, cx: &mut Cx, call: &ServiceCall, args: Args) -> Result<Option<ToolResult>, String> {
        let listing = call.tool == "webmcp_list";
        if listing && args.flag("watch", false) {
            if !self.remote.webmcp_watch.contains(&call.call_id) {
                self.remote.webmcp_watch.push(call.call_id.clone());
            }
            return Ok(None);
        }
        let mut target = self.target(&call.tool, &args)?;
        let tab = target.source.tab;
        // A live browser endpoint represents one context. Never expose the
        // underlying profile tag or use a caller's ID to select a profile.
        if args.uint("context_id").is_some_and(|id| id != 0)
            || args.uint("tab_id").is_some_and(|id| id != tab.0) { return Err(CHANGED.into()); }
        let native = self.native.as_ref().ok_or(NATIVE_REQUIRED)?;
        let Some((origin, frame, doc)) = native.webmcp_document(tab) else {
            if listing { return Ok(Some(ai::webmcp_list_reply(&call.call_id, BrowserContextId(0), TabHandle(tab.0), vec![]))); }
            return Err(CHANGED.into());
        };
        let address = origin.to_string();
        if args.uint("frame_id").is_some_and(|id| id != frame) || !ai::allowed_url(&address)
            || (!listing && (args.uint("expected_doc_incarnation") != Some(doc)
                || args.string("expected_origin") != Some(address.as_str()))) { return Err(CHANGED.into()); }
        self.ask_tool(cx, &call.call_id, tab, SiteQuery::WebMcpList, move |view, cx, id, reply| {
            let Ok(SiteReply::WebMcpTools(descriptors)) = reply else { return Some(no_answer(id, reply)) };
            if view.native.as_ref().and_then(|n| n.webmcp_document(tab)) != Some((origin, frame, doc)) {
                return Some(ToolResult::refused(id, CHANGED));
            }
            let tools = view.remote.webmcp.from_document(&address, FrameId(frame), DocIncarnation(doc), descriptors);
            if listing { return Some(ai::webmcp_list_reply(id, BrowserContextId(0), TabHandle(tab.0), tools)); }
            target.webmcp = tools.into_iter().find(|t| args.string("name") == Some(t.descriptor.name.as_str()));
            if target.webmcp.is_none() { return Some(ToolResult::refused(id, CHANGED)); }
            view.prompt_action(cx, id, "webmcp_call".into(), args, target, Vec::new());
            None
        });
        Ok(None)
    }

    fn invoke_webmcp(&mut self, cx: &mut Cx, id: &str, args: Args, target: Target) -> Option<ToolResult> {
        let tab = target.source.tab;
        let mut run = Run::new("webmcp_call".into(), args, self.observe(cx, target), Vec::new());
        self.ask_tool(cx, id, tab, SiteQuery::WebMcpList, move |view, cx, id, reply| {
            let Ok(SiteReply::WebMcpTools(descriptors)) = reply else { return Some(no_answer(id, reply)) };
            let Some((origin, frame, doc)) = view.native.as_ref().and_then(|n| n.webmcp_document(tab)) else {
                return Some(ToolResult::denied(id, CHANGED));
            };
            let (frame_id, doc_incarnation) = (FrameId(frame), DocIncarnation(doc));
            let tools = view.remote.webmcp.from_document(&origin.to_string(), frame_id, doc_incarnation, descriptors);
            let Some(tool) = run.target.approved.webmcp.as_ref().filter(|tool| tools.contains(tool)) else {
                return Some(ToolResult::denied(id, CHANGED));
            };
            if run.target.snapshot.get().is_none() || run.target.network.get().is_none() {
                return Some(ToolResult::unavailable(id, "missing pre-action observations"));
            }
            let Ok(arguments_json) = checked_arguments(run.args.0.get("arguments").unwrap()) else {
                return Some(ToolResult::refused(id, "invalid WebMCP arguments"));
            };
            let Ok(call_id) = view.remote.webmcp.next_call_id() else {
                return Some(ToolResult::unavailable(id, "WebMCP call IDs exhausted"));
            };
            let invocation = WebMcpInvocation {
                call_id, arguments_json, expected_doc_incarnation: doc, user_confirmed: true,
                expected_origin: tool.descriptor.origin.clone(), name: tool.descriptor.name.clone(),
            };
            if view.remote.asked.iter().any(|a| a.webmcp.is_some()) {
                return Some(ToolResult::unavailable(id, "another WebMCP call is running"));
            }
            let broker = &view.remote.webmcp_broker;
            let peer = AuthenticatedPeer { context_id: BrowserContextId(0), process_incarnation: ProcessIncarnation(frame) };
            let scope = CapabilityScope::WebMcpTool {
                tab_id: TabHandle(tab.0), origin, frame_id, doc_incarnation, name: invocation.name.clone(),
            };
            let lifetime = CapabilityLifetime::Document { frame_id, doc_incarnation };
            let Ok(grant) = broker.bind_frame(peer.context_id, TabHandle(tab.0), frame_id)
                .and_then(|_| broker.mint(peer, scope.clone(), lifetime)) else {
                return Some(ToolResult::denied(id, CHANGED));
            };
            if broker.authorize(peer, grant.id, 0, |actual| actual == &scope).is_err() {
                broker.revoke_document(peer.context_id, frame_id, doc_incarnation);
                return Some(ToolResult::denied(id, CHANGED));
            }
            view.ask_tool(cx, id, tab, SiteQuery::WebMcpInvoke(invocation), move |view, cx, id, reply| {
                let broker = &view.remote.webmcp_broker;
                let live = broker.authorize(peer, grant.id, 0, |actual| actual == &scope).is_ok();
                broker.revoke_document(peer.context_id, frame_id, doc_incarnation);
                let Ok(SiteReply::WebMcpResult(result)) = reply else { return Some(no_answer(id, reply)) };
                if !live { return Some(ToolResult::denied(id, CHANGED)); }
                run.target.webmcp = Some(clean_outcome(result));
                view.end_run(cx, id, run)
            });
            None
        });
        None
    }

    fn target(&self, tool: &str, args: &Args) -> Result<Target, String> {
        let source = self.remote.document.ok_or("no active tab")?;
        let tab = match tool {
            "switch_tab" => match (args.uint("tab_id"), args.uint("index")) {
                (Some(id), None) => self.tabs.index_of(TabId(id)),
                (None, Some(i)) => usize::try_from(i).ok(),
                _ => return Err("provide a tab_id or an index".into()),
            },
            "close_tab" => self.tabs.index_of(args.uint("tab_id").map(TabId).unwrap_or(source.tab)),
            _ => Some(self.tabs.active),
        }.and_then(|i| self.tabs.tabs.get(i)).ok_or("no such tab")?;
        let native = self.native.as_ref().and_then(|n| n.tabs.get(&tab.id));
        let url = match tool {
            "navigate" | "new_tab" => args.required("url")?,
            "history" if args.string("op") != Some("stop") => {
                let history = &native.ok_or("cannot verify history destination")?.history;
                let index = match args.required("op")? {
                    "back" => history.cursor().checked_sub(1),
                    "forward" => history.cursor().checked_add(1),
                    _ => Some(history.cursor()),
                };
                &index.and_then(|i| history.get(i)).ok_or("no such history entry")?.url
            }
            _ => &tab.url,
        };
        if matches!(tool, "navigate" | "new_tab" | "history") && args.string("op") != Some("stop")
            && (EgressPolicy::default().check(url).is_err() || private_url(url)) {
            return Err("navigation requires a public HTTP(S) destination or about:blank".into());
        }
        Ok(Target {
            source, destination: Document::of(tab, self.native.as_ref()), url: url.into(),
            snapshot: native.filter(|_| matches!(tool, "act" | "batch")).and_then(|t| t.last_tool_snapshot),
            page: None, webmcp: None,
        })
    }

    fn authorize(&mut self, cx: &mut Cx, call: &ServiceCall, args: Args) -> Result<Option<ToolResult>, String> {
        let mut target = self.target(&call.tool, &args)?;
        if !matches!(call.tool.as_str(), "act" | "batch") {
            self.prompt_action(cx, &call.call_id, call.tool.clone(), args, target, Vec::new());
            return Ok(None);
        }
        let tab = target.source.tab;
        let actions = args.actions(&call.tool, target.snapshot)?;
        if self.native.is_none() { return Ok(Some(ToolResult::unavailable(&call.call_id, NATIVE_REQUIRED))); }
        let tool = call.tool.clone();
        self.ask_tool(cx, &call.call_id, tab, SiteQuery::A11yPageState, move |view, cx, id, reply| {
            target.page = Some(match page_revision(id, reply) {
                Ok(page) => page,
                Err(error) => return Some(error),
            });
            let query = SiteQuery::A11yGrant { actions: actions.clone() };
            view.ask_tool(cx, id, tab, query, move |view, cx, id, reply| {
                let grants = match reply {
                    Ok(SiteReply::A11yGrant(grants)) => grants,
                    other => return Some(no_answer(id, other)),
                };
                if grants.len() != actions.len() || grants.iter().zip(actions)
                    .any(|(grant, action)| grant.as_ref().is_ok_and(|g| g.action != action)) {
                    return Some(ToolResult::denied(id, CHANGED));
                }
                if grants.iter().any(Result::is_ok) {
                    view.prompt_action(cx, id, tool, args, target, grants);
                    return None;
                }
                let mut run = ai::Run::new(tool, args, target, grants);
                while let Some((index, Err(error))) = run.grants.next() {
                    if !run.note(index, Err(error)) { break; }
                }
                Some(batch_reply(id, &run.batch, run.single(), None))
            });
            None
        });
        Ok(None)
    }

    fn prompt_action(&mut self, cx: &mut Cx, id: &str, tool: String, args: Args, target: Target, grants: Vec<Grant>) {
        let mut lines = vec![format!("Tab {}  {}", target.destination.tab.0, ai::display_url(&target.url))];
        let actions = match tool.as_str() {
            "batch" => args.0.get("actions").and_then(Value::as_arr).unwrap_or_default(),
            "act" => std::slice::from_ref(&args.0),
            _ => &[],
        };
        lines.extend(actions.iter().zip(&grants)
            .map(|(action, grant)| format!("{}: {}", action_description(action), grant_description(grant))));
        match tool.as_str() {
            "webmcp_call" => {
                let Some(tool) = &target.webmcp else { return };
                lines.push(format!("Site tool {} on {}", tool.descriptor.name, tool.descriptor.origin));
            }
            "history" => lines.push(args.string("op").unwrap().into()),
            "som_overlay" => lines.push(format!("Show badges: {}", args.flag("enabled", false))),
            _ => {}
        }
        let policy = EgressPolicy::default();
        let destructive = matches!(tool.as_str(), "navigate" | "new_tab" | "history" | "webmcp_call")
            || grants.iter().flatten().any(|g| !matches!(policy.risk(g), Ok(makepad_ai_services::Risk::Act)));
        let label = if destructive { "Allow potentially destructive browser action" } else { "Allow browser tool" };
        let ticket = cx.ask_confirmation(format!("{label} {tool}?"), lines);
        self.remote.approvals.push(Approval { ticket, id: id.into(), tool, args, target, grants });
    }

    pub(crate) fn confirmed_calls(&mut self, cx: &mut Cx) {
        while let Some((index, allow)) = self.remote.approvals.iter().enumerate()
            .find_map(|(i, a)| cx.take_confirmation_answer(*a.ticket).map(|allow| (i, allow)))
        {
            if !self.ai_access(cx) || self.remote.approvals.is_empty() { break }
            let Approval { id, tool, args, target, grants, .. } = self.remote.approvals.remove(index);
            let result = if !allow {
                Some(ToolResult::denied(&id, "Browser action declined"))
            } else if target.webmcp.is_some() {
                self.invoke_webmcp(cx, &id, args, target)
            } else if target.page.is_some() {
                let observation = self.observe(cx, target);
                self.run_next(cx, &id, Run::new(tool, args, observation, grants))
            } else {
                self.execute_approved(cx, &id, tool, args, target)
            };
            if let Some(result) = result { self.remote.push_done(result); }
        }
    }

    fn observe(&mut self, cx: &mut Cx, approved: Target) -> Observation {
        let tab = approved.source.tab;
        let before_url = self.tabs.active().map_or_else(String::new, |t| t.url.clone());
        let snapshot = Rc::new(Cell::new(None));
        let base = snapshot.clone();
        self.ask(cx, tab, SiteQuery::A11ySnapshot { filter: WebA11yFilter::default() }, move |_, _, reply| {
            if let Ok(SiteReply::A11ySnapshot(s)) = reply { base.set(Some(s.snapshot_id)); }
        });
        let network = Rc::new(Cell::new(None));
        let last = network.clone();
        let query = SiteQuery::A11yNetworkTail { limit: 1, only_errors: false, since_id: None };
        self.ask(cx, tab, query, move |_, _, reply| {
            if let Ok(SiteReply::A11yNetworkTail(rows)) = reply { last.set(Some(rows.last().map(|r| r.id))); }
        });
        let console = self.native.as_ref().and_then(|n| n.tabs.get(&tab)).and_then(|t| t.log.back()).map_or(0, |e| e.seq);
        let tabs = self.tabs.tabs.iter().map(|t| t.id).collect();
        Observation { approved, before_url, snapshot, network, console, tabs, webmcp: None }
    }

    fn execute_approved(&mut self, cx: &mut Cx, id: &str, tool: String, args: Args, target: Target) -> Option<ToolResult> {
        if !self.target(&tool, &args).is_ok_and(|current| current == target) {
            return Some(ToolResult::denied(id, CHANGED));
        }
        let before = (self.native.is_some() && matches!(tool.as_str(), "navigate" | "history")).then(|| self.observe(cx, target));
        let reply = self.dispatch(cx, id, &tool, &args).unwrap_or_else(|e| Some(ToolResult::refused(id, e)));
        if !self.ai_access(cx) { return Some(ToolResult::refused(id, PRIVATE)); }
        let Some(before) = before else { return reply };
        if reply.as_ref().is_some_and(|r| !r.outcome.is_ok()) { return reply; }
        let mut run = Run::new(tool, args, before, Vec::new());
        run.batch.navigated = run.args.string("op") != Some("stop");
        if run.batch.navigated {
            self.remote.navigation = Some((id.into(), run.target.approved.url.clone()));
        }
        if let Some(wait) = self.remote.waits.iter_mut().find(|w| w.id == id) {
            wait.continuation = Some(run);
            return None;
        }
        self.end_run(cx, id, run)
    }

    /// Runs the next action of an approved call, or ends the call after its last one. The page is
    /// asked how it is before each: the first needs it as the person was shown it, and every one
    /// the same document, still open to tools. The page then holds the action to its own grant.
    fn run_next(&mut self, cx: &mut Cx, id: &str, mut run: Run) -> Option<ToolResult> {
        let Some((index, grant)) = run.grants.next() else { return self.end_run(cx, id, run) };
        let tab = run.target.approved.source.tab;
        self.ask_tool(cx, id, tab, SiteQuery::A11yPageState, move |view, cx, id, reply| {
            let page = match page_revision(id, reply) {
                Ok(page) => page,
                Err(error) => return Some(error),
            };
            if run.target.snapshot.get().is_none() || run.target.network.get().is_none() {
                return Some(ToolResult::unavailable(id, "missing pre-action observations"));
            }
            let shown = &run.target.approved;
            let same_document = shown.page.as_ref().is_some_and(|p| p.document == page.document)
                && view.target(&run.tool, &run.args).is_ok_and(|t|
                    (t.source, t.destination, &t.url) == (shown.source, shown.destination, &shown.url)
                    && (index != 0 || (t.snapshot == shown.snapshot && shown.page.as_ref() == Some(&page))));
            if index == 0 && !same_document { return Some(ToolResult::denied(id, CHANGED)); }
            let scope = view.native.as_ref().and_then(|native| native.grant_scope(tab));
            let grant = match grant {
                Ok(grant) if same_document && scope == Some(grant.scope)
                    && EgressPolicy::default().risk(&grant).is_ok()
                    && !grant.target.as_ref().is_some_and(|t| private_url(&t.leads_to)) => grant,
                Ok(_) => return view.ran(cx, id, run, index, Err(AiActionError::NotAuthorized { detail: CHANGED.into() })),
                Err(error) => return view.ran(cx, id, run, index, Err(error)),
            };
            view.ask_tool(cx, id, tab, SiteQuery::A11yExecuteGranted { grant }, move |view, cx, id, reply| match reply {
                Ok(SiteReply::A11yExecute(outcome)) => view.ran(cx, id, run, index, outcome),
                Err(SiteError::Timeout) => Some(ToolResult::timed_out(id, "the page did not answer in time; it may still act")),
                other => Some(no_answer(id, other)),
            });
            None
        });
        None
    }

    fn ran(&mut self, cx: &mut Cx, id: &str, mut run: Run, index: usize, outcome: Result<AiActionResult, AiActionError>) -> Option<ToolResult> {
        if run.note(index, outcome) { self.run_next(cx, id, run) } else { self.end_run(cx, id, run) }
    }

    fn end_run(&mut self, cx: &mut Cx, id: &str, run: Run) -> Option<ToolResult> {
        let navigating = matches!(run.tool.as_str(), "navigate" | "history") && run.batch.navigated;
        self.collect_effects(cx, id, run, navigating);
        None
    }

    fn collect_effects(&mut self, cx: &mut Cx, id: &str, mut run: Run, navigating: bool) {
        let tab = run.target.approved.source.tab;
        if self.remote.document.and_then(|d| d.placement).map(|p| p.0) != run.target.approved.source.placement.map(|p| p.0) {
            run.target.snapshot.set(None);
            run.target.network.set(None);
        }
        let query = SiteQuery::A11yDiff { since_snapshot_id: run.target.snapshot.get(), filter: WebA11yFilter::default() };
        self.ask_tool(cx, id, tab, query, move |view, cx, id, reply| {
            let Ok(SiteReply::A11yDiff(diff)) = reply else { return Some(no_answer(id, reply)) };
            let query = SiteQuery::A11yNetworkTail { limit: usize::MAX, only_errors: false, since_id: run.target.network.get().flatten() };
            view.ask_tool(cx, id, tab, query, move |view, cx, id, reply| {
                let Ok(SiteReply::A11yNetworkTail(rows)) = reply else { return Some(no_answer(id, reply)) };
                view.ask_tool(cx, id, tab, SiteQuery::A11yPageState, move |view, cx, id, reply| {
                    let Ok(SiteReply::A11yPageState(page)) = reply else { return Some(no_answer(id, reply)) };
                    if private_url(&page.url) || private_text(&page.title) { return Some(ToolResult::refused(id, PRIVATE)); }
                    if (diff.doc_id, diff.dom_generation) != (page.doc_id, page.dom_generation) {
                        // The navigation committed between the two replies. Read
                        // the bundle for that commit without repeating the action.
                        if navigating && ai::display_url(&run.target.approved.url) == ai::display_url(&page.url) {
                            view.collect_effects(cx, id, run, false);
                            return None;
                        }
                        return Some(ToolResult::failed(id, "page changed while collecting action effects"));
                    }
                    run.batch.diff = Some(diff);
                    Some(view.acted(cx, id, run, page, rows))
                });
                None
            });
            None
        });
    }

    /// One command of the remote endpoint; `Err` names the call `browser_result` asks for when
    /// the page has not answered yet.
    pub(crate) fn remote_command(&mut self, cx: &mut Cx, command: &str, args: &[(String, String)]) -> Result<ToolResult, String> {
        self.confirmed_calls(cx);
        if !self.ai_access(cx) { return Ok(ToolResult::refused("", PRIVATE)); }
        self.end_unanswered(cx);
        self.remote.done.retain(|(at, result)| !result.call_id.starts_with(COMMAND) || at.elapsed() < KEEP_TIME);
        if command == "browser_result" {
            let id = args.iter().find(|(key, _)| key == "id").map_or("", |(_, value)| value.as_str());
            if id.starts_with(COMMAND) {
                if let Some(result) = self.remote.take_done(id) { return Ok(result); }
            }
            let waiting = id.starts_with(COMMAND) && (self.remote.asked.iter().any(|a| a.id == id)
                || self.remote.approvals.iter().any(|a| a.id == id));
            return if waiting { Err(id.into()) } else { Ok(ToolResult::refused(id, "no such call")) };
        }
        let mut call = match cli_call(command, args) {
            Ok(call) => call,
            Err(error) => return Ok(ToolResult::refused("", error)),
        };
        self.remote.commands += 1;
        call.call_id = format!("{COMMAND}{command}:{}", self.remote.commands);
        self.browser_call(cx, &call).ok_or(call.call_id)
    }

    /// Asks the tab's page for a tool call; `then` gives the call's result, or asks on.
    fn ask_tool(&mut self, cx: &mut Cx, id: &str, tab: TabId, query: SiteQuery,
        then: impl FnOnce(&mut WebView, &mut Cx, &str, Result<SiteReply, SiteError>) -> Option<ToolResult> + 'static) {
        self.remote.questions += 1;
        let question = self.remote.questions;
        let webmcp = match &query {
            SiteQuery::WebMcpInvoke(call) => Some((tab, call.call_id)),
            _ => None,
        };
        self.remote.asked.push(Asked { question, webmcp, id: id.into(), at: Instant::now(), then: Box::new(then) });
        self.ask(cx, tab, query, move |view, cx, reply| view.answer_tool(cx, question, reply));
        self.remote.wake(cx);
    }

    /// Goes on with the call that asked, unless it was cancelled or ran out of time.
    fn answer_tool(&mut self, cx: &mut Cx, question: u64, reply: Result<SiteReply, SiteError>) {
        if !self.ai_access(cx) { return; }
        let Some(i) = self.remote.asked.iter().position(|a| a.question == question) else { return };
        let Asked { id, then, .. } = self.remote.asked.remove(i);
        let before = self.remote.document;
        if let Some(result) = then(self, cx, &id, reply) {
            let result = if !self.ai_access(cx) { ToolResult::refused(id, PRIVATE) }
                else if self.remote.document != before { ToolResult::refused(id, CHANGED) }
                else { result };
            self.remote.push_done(result);
        }
    }

    /// Ends the calls whose page did not answer in time.
    fn end_unanswered(&mut self, cx: &mut Cx) {
        let late: Vec<u64> = self.remote.asked.iter().filter(|a| a.at.elapsed() >= ANSWER_TIME).map(|a| a.question).collect();
        for question in late {
            self.cancel_webmcp(cx, |a| a.question == question);
            self.answer_tool(cx, question, Err(SiteError::Timeout));
        }
    }

    /// Only a new page revision or the end of the quiet window needs another question.
    fn sample_wait(&mut self, cx: &mut Cx, serial: u64) {
        let Some(wait) = self.remote.waits.iter_mut().find(|w| w.serial == serial) else { return };
        let tab = wait.tab;
        let Some(page) = self.native.as_ref().and_then(|n| n.tabs.get(&tab)) else { return };
        if !wait.begin((page.revision, page.frame_revision)) { return; }
        if let WaitCondition::Page(condition) = &wait.condition {
            let query = SiteQuery::A11yCheckCondition { condition: condition.clone(), options: wait.options };
            self.ask(cx, tab, query, move |view, cx, reply| {
                if !view.ai_access(cx) { return; }
                let Some(wait) = view.remote.waits.iter_mut().find(|w| w.serial == serial) else { return };
                wait.matched = matches!(reply, Ok(SiteReply::A11yCheckCondition(true)));
            });
        }
        self.ask(cx, tab, SiteQuery::A11ySettleStatus, move |view, cx, reply| {
            if !view.ai_access(cx) { return; }
            let Some(i) = view.remote.waits.iter().position(|w| w.serial == serial) else { return };
            if let Ok(SiteReply::A11ySettleStatus(status)) = reply {
                let rev = view.native.as_ref().and_then(|n| n.tabs.get(&tab))
                    .and_then(|t| t.latest_frame.as_ref()).map(|f| f.frame_rev);
                view.remote.waits[i].observe(status, rev);
                SignalToUI::set_ui_signal();
            } else {
                let wait = view.remote.waits.remove(i);
                view.remote.push_done(no_answer(&wait.id, reply));
            }
        });
    }

    /// The page ran an AI's actions: its news, its parts and the call's result.
    fn acted(&mut self, cx: &mut Cx, id: &str, run: Run, page: wt::AiPageState, rows: Vec<wt::AiNetworkEntry>) -> ToolResult {
        let before = &run.target;
        let tab = before.approved.source.tab;
        let Some(native) = &mut self.native else { return ToolResult::unavailable(id, NATIVE_REQUIRED) };
        let Some(t) = native.tabs.get(&tab) else { return ToolResult::refused(id, CHANGED) };
        let effects = ai::Effects {
            target: obj(vec![("tab_id", integer(tab.0)), ("frame_id", integer(before.approved.webmcp.as_ref().map_or(0, |tool| tool.descriptor.frame_id))),
                ("doc_incarnation", optional(t.latest_frame.as_ref(), |f| integer(f.doc_incarnation)))]),
            before_url: before.before_url.clone(),
            navigated: run.batch.navigated || page.url != before.before_url,
            after_url: page.url,
            console: t.log.iter().filter(|e| e.from_page && e.seq > before.console)
                .map(|e| ai::console_json(e.seq, e.level, &e.text)).collect(),
            network: rows.iter().map(ai::network_json).collect(),
            opened: self.tabs.tabs.iter().filter(|t| !before.tabs.contains(&t.id)).map(|t| t.id.0).collect(),
            prompts: page.pending_permissions.iter().map(|p| obj(vec![
                ("prompt_id", integer(p.prompt_id)), ("kind", s(p.kind.as_str())), ("origin", s(ai::display_url(&p.origin))),
            ])).collect(),
            downloads: Vec::new(),
            elapsed_ms: run.start.elapsed().as_millis() as u64,
        };
        if let Some(diff) = &run.batch.diff { native.remember_snapshot(tab, diff.snapshot_id); }
        native.invalidate_parts(tab);
        self.native_surface.redraw(cx);
        self.after_native(cx);
        if let Some(outcome) = &before.webmcp {
            ai::webmcp_reply(id, outcome, effects, run.batch.diff.as_ref())
        } else if matches!(run.tool.as_str(), "navigate" | "history") {
            ai::navigation_reply(id, effects, run.batch.diff.as_ref())
        } else {
            batch_reply(id, &run.batch, run.single(), Some(effects))
        }
    }

    fn tab_json(&self, index: usize) -> Value {
        let tab = &self.tabs.tabs[index];
        obj(vec![
            ("untrusted_content", Value::Bool(true)),
            ("index", integer(index as u64)),
            ("tab_id", integer(tab.id.0)),
            ("url", s(ai::display_url(&tab.url))),
            ("title", s(ai::display_title(&tab.display_title(), &tab.url))),
            ("active", Value::Bool(self.active_id() == Some(tab.id))),
            ("loading", Value::Bool(tab.loading)),
            ("can_go_back", Value::Bool(tab.can_go_back)),
            ("can_go_forward", Value::Bool(tab.can_go_forward)),
            ("engine", s(if self.native.is_some() { "Native" } else { "CEF" })),
        ])
    }

    fn dispatch(&mut self, cx: &mut Cx, id: &str, tool: &str, args: &Args) -> Result<Option<ToolResult>, String> {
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
                        ai::display_title(&t.display_title(), &t.url),
                        ai::display_url(&t.url)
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
            if tool == "new_tab" {
                let tab = self.new_tab(cx, url, args.flag("activate", true));
                let data = self.tab_json(self.tabs.index_of(tab).unwrap());
                return Ok(Some(
                    ToolResult::ok(id, format!("opened a new tab at {}", ai::display_url(url)), "navigating")
                        .with_data(data.to_json()),
                ));
            }
        }
        let Some(tab) = active else {
            return Ok(Some(ToolResult::unavailable(id, "there is no active browser tab")));
        };
        match tool {
            "page" => {
                let shown = self.tab_json(self.tabs.index_of(tab).unwrap());
                if self.native.is_none() { return Ok(Some(ai::page_reply(id, &shown))); }
                self.ask_tool(cx, id, tab, SiteQuery::A11yPageState, move |_, _, id, state| Some(match state {
                    Ok(SiteReply::A11yPageState(state)) => ai::page_reply(id, &page_json(&state)),
                    _ => ai::page_reply(id, &shown),
                }));
                return Ok(None);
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
                if !self.ai_access(cx) { return Ok(Some(ToolResult::refused(id, PRIVATE))); }
                if !args.flag("wait_settled", false) {
                    return Ok(Some(ToolResult::ok(
                        id,
                        format!("navigating to {}", ai::display_url(url)),
                        "navigating",
                    )));
                }
            }
            _ => {}
        }
        // Validate semantic argument combinations before checking engine availability.
        let last = self.native.as_ref().and_then(|n| n.tool_snapshot(tab));
        let wait = matches!(tool, "wait" | "navigate").then(|| args.wait()).transpose()?;
        let snapshot = (tool == "snapshot").then(|| args.snapshot_query(last)).transpose()?;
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
            let capture = move |view: &mut WebView, cx: &mut Cx, id: &str, snapshot: Option<WebA11ySnapshot>| {
                let placement = view.native.as_mut().and_then(|native| {
                    if let Some(snapshot) = &snapshot { native.remember_snapshot(tab, snapshot.snapshot_id); }
                    native.tabs.get(&tab).map(|t| (t.wire_id, t.latest_frame.as_ref().map_or(0, |f| f.nav_epoch)))
                });
                view.remote.capturing.push(id.into());
                view.remote.captures.queue(CaptureRequest { id: id.into(), tab, placement, scale, som, interactive, snapshot });
                view.remote.wake(cx);
            };
            if self.native.is_none() {
                capture(self, cx, id, None);
                return Ok(None);
            }
            let filter = WebA11yFilter { viewport_only: true, interactive_only: interactive, ..Default::default() };
            self.ask_tool(cx, id, tab, SiteQuery::A11ySnapshot { filter }, move |view, cx, id, reply| {
                capture(view, cx, id, match reply { Ok(SiteReply::A11ySnapshot(snapshot)) => Some(snapshot), _ => None });
                None
            });
            return Ok(None);
        }
        let Some(native) = &mut self.native else {
            return Ok(Some(ToolResult::unavailable(id, NATIVE_REQUIRED)));
        };
        if let Some((condition, options)) = wait {
            self.remote.questions += 1;
            let serial = self.remote.questions;
            self.remote.waits.push(Wait::new(id, tab, serial, condition, options));
            self.sample_wait(cx, serial);
            self.remote.wake(cx);
            return Ok(None);
        }
        let limit = args.uint("limit").unwrap_or(50) as usize;
        let result = match tool {
            "snapshot" => {
                let query = snapshot.unwrap();
                let as_json = args.string("format") == Some("json");
                let scoped = args.string("root_ref").is_some() || args.string("root_css").is_some();
                let budget = args.uint("max_bytes");
                self.ask_tool(cx, id, tab, query, move |view, cx, id, reply| {
                    let Some((snapshot, result)) = reply.as_ref().ok().and_then(|r| ai::snapshot_reply(id, r, as_json, scoped, budget))
                        else { return Some(no_answer(id, reply)) };
                    if !result.outcome.is_ok() { return Some(result); }
                    if let Some(native) = &mut view.native {
                        native.remember_snapshot(tab, snapshot);
                        // The badges show the references this snapshot gave out too.
                        if view.remote.overlay { native.invalidate_parts(tab); }
                    }
                    if view.remote.overlay { view.native_surface.redraw(cx); }
                    Some(result)
                });
                return Ok(None);
            }
            "network_tail" => {
                let query = SiteQuery::A11yNetworkTail { limit, only_errors: args.flag("only_errors", false), since_id: args.uint("since_id") };
                self.ask_tool(cx, id, tab, query, |_, _, id, reply| {
                    let rows = match reply {
                        Ok(SiteReply::A11yNetworkTail(rows)) => rows,
                        other => return Some(no_answer(id, other)),
                    };
                    let values = rows.iter().map(ai::network_json).collect();
                    Some(tail_reply(id, values, "network"))
                });
                return Ok(None);
            }
            "console_tail" => {
                let since = args.uint("since_seq").unwrap_or(0);
                let (_, rows) = native.console(tab).unwrap();
                let mut values = rows
                    .iter()
                    .rev()
                    .filter(|e| e.from_page && e.level >= min_level && e.seq > since)
                    .take(limit)
                    .map(|e| ai::console_json(e.seq, e.level, &e.text))
                    .collect::<Vec<_>>();
                values.reverse();
                tail_reply(id, values, "console")
            }
            "som_overlay" => {
                self.remote.overlay = args.flag("enabled", false);
                self.native_surface.redraw(cx);
                let reply = |id: &str, on| ok(id, obj(vec![("enabled", Value::Bool(on))]), "overlay updated");
                if !self.remote.overlay {
                    self.remote.marks = None;
                    return Ok(Some(reply(id, false)));
                }
                // A badge is the reference an AI has for a control, and only its snapshots give those out.
                self.ask_tool(cx, id, tab, SiteQuery::A11ySnapshot { filter: WebA11yFilter::default() }, move |view, cx, id, answer| {
                    if !matches!(answer, Ok(SiteReply::A11ySnapshot(_))) { return Some(no_answer(id, answer)); }
                    if let Some(native) = &mut view.native { native.invalidate_parts(tab); }
                    view.native_surface.redraw(cx);
                    Some(reply(id, true))
                });
                return Ok(None);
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
    let b = n.clipped_bounds;
    ax::Node {
        role,
        role_description: role_description.unwrap_or_default().into(),
        name: n.name.to_string(),
        description: n.description.to_string(),
        value: if states.contains(S::PROTECTED) && !n.value.is_empty() {
            "••••".into()
        } else {
            n.value.to_string()
        },
        states,
        actions,
        bounds: if states.contains(S::OFFSCREEN) {
            ax::Rect::default()
        } else {
            ax::Rect { x: origin.x as f32 + b.x, y: origin.y as f32 + b.y, w: b.width, h: b.height }
        },
        placeholder: n.placeholder.to_string(),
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
        for n in &snap.nodes {
            if lookup.is_none() && n.states.contains(WebA11yStates::OFFSCREEN) {
                continue;
            }
            if matches!(lookup,Some(SemanticLookup::Key(key)) if *key != n.stable_key) {
                continue;
            }
            let node = os_node(n, origin);
            if matches!(lookup,Some(SemanticLookup::Terms(q)) if !q.matches(&node)) {
                continue;
            }
            out.push((n.stable_key, n.parent_key, node));
        }
    }

    /// Does what an assistive technology asks of a page part. What the page's snapshot already
    /// rules out is refused at once; the page itself may answer later, and the action counts as
    /// handled meanwhile.
    pub(crate) fn handle_web_action(&mut self, cx: &mut Cx, key: u64, req: &ax::ActionRequest) -> ax::ActionResult {
        use ax::ActionResult as R;
        let Some(tab) = self.active_id() else { return R::NoSuchNode };
        let Some(native) = &mut self.native else { return R::Unsupported };
        let outcome = Rc::new(Cell::new(None));
        let heard = Rc::downgrade(&outcome);
        // A part outside the window the snapshot has is fetched with what is around it.
        let fetch = native.os_snapshot().is_none_or(|snap| snap.omitted_nodes > 0 && of_document(snap, key)
            && !snap.nodes.iter().any(|n| n.stable_key == key));
        if fetch {
            let req = req.clone();
            let window = WebA11yWindow { around: Some(key), ..Default::default() };
            self.ask(cx, tab, SiteQuery::A11yOsSnapshot { window }, move |view, cx, reply| {
                if let (Ok(SiteReply::A11yOsSnapshot(snapshot)), Some(native)) = (reply, &mut view.native) {
                    native.invalidate_parts(tab);
                    if let Some(tab) = native.tabs.get_mut(&tab) { tab.keep_parts(snapshot); }
                }
                view.act_on_part(cx, tab, key, &req, heard);
            });
        } else {
            self.act_on_part(cx, tab, key, req, heard);
        }
        self.after_native(cx);
        outcome.take().unwrap_or(R::Handled)
    }

    fn act_on_part(&mut self, cx: &mut Cx, tab: TabId, key: u64, req: &ax::ActionRequest, heard: Heard) {
        use ax::ActionResult as R;
        let snapshot = self.native.as_ref().filter(|_| self.active_id() == Some(tab)).and_then(NativeBackend::os_snapshot);
        let Some((snap, node)) = snapshot.filter(|snap| of_document(snap, key))
            .and_then(|snap| Some((snap, snap.nodes.iter().find(|n| n.stable_key == key)?))) else { return hear(&heard, R::NoSuchNode) };
        if req.action == ax::Actions::PRESS && (node.states.contains(WebA11yStates::DISABLED) || node.states.contains(WebA11yStates::OCCLUDED)) {
            return hear(&heard, R::Disabled);
        }
        if let (ax::Actions::REPLACE_TEXT, ax::ActionArg::Replace(start, end, replacement)) = (req.action, &req.arg) {
            let edit = Edit { key, range: *start as usize..*end as usize, replacement: replacement.clone() };
            let focus = AiBrowserAction::Focus { target: part_locator(snap, key) };
            self.replace_range(cx, tab, focus, edit, heard);
        } else {
            let Some(action) = part_action(node, snap, req) else { return hear(&heard, R::Unsupported) };
            self.execute_part(cx, tab, action, heard);
        }
    }

    fn execute_part(&mut self, cx: &mut Cx, tab: TabId, action: AiBrowserAction, heard: Heard) {
        self.ask(cx, tab, SiteQuery::A11yExecute { action }, move |view, cx, reply| match reply {
            Ok(SiteReply::A11yExecute(Ok(_))) => {
                if let Some(native) = &mut view.native { native.invalidate_parts(tab); }
                view.native_surface.redraw(cx);
                hear(&heard, ax::ActionResult::Handled);
            }
            Ok(SiteReply::A11yExecute(Err(error))) => refuse(cx, &heard, &error),
            _ => hear(&heard, ax::ActionResult::NoSuchNode),
        });
    }

    /// OS byte ranges address the editable text, which is in the frame the page commits once the
    /// field has the focus. Focus can change the page, through a listener of its own too, so only
    /// the same field, focused, is edited.
    fn replace_range(&mut self, cx: &mut Cx, tab: TabId, focus: AiBrowserAction, edit: Edit, heard: Heard) {
        self.ask(cx, tab, SiteQuery::A11yExecute { action: focus }, move |view, cx, reply| {
            match reply {
                Ok(SiteReply::A11yExecute(Ok(_))) => {}
                Ok(SiteReply::A11yExecute(Err(error))) => return refuse(cx, &heard, &error),
                _ => return hear(&heard, ax::ActionResult::NoSuchNode),
            }
            let window = WebA11yWindow { around: Some(edit.key), ..Default::default() };
            view.ask(cx, tab, SiteQuery::A11yOsSnapshot { window }, move |view, cx, reply| {
                let Ok(SiteReply::A11yOsSnapshot(fresh)) = reply else { return hear(&heard, ax::ActionResult::NoSuchNode) };
                let Edit { key, range, replacement } = edit;
                let text = match &view.native {
                    Some(_) if fresh.focused_key != Some(key) => Err("editable field lost focus"),
                    Some(native) => edited_text(native, tab, range, &replacement),
                    None => return hear(&heard, ax::ActionResult::NoSuchNode),
                };
                match text {
                    Ok(text) => {
                        let target = part_locator(&fresh, key);
                        view.execute_part(cx, tab, AiBrowserAction::ClearAndFill { target, text, submit: false }, heard);
                    }
                    Err(why) => refuse(cx, &heard, &AiActionError::InvalidArgument { detail: why.into() }),
                }
            });
        });
    }
}

/// Whether the part `key` is of the document `snap` was taken of.
fn of_document(snap: &WebA11ySnapshot, key: u64) -> bool {
    snap.doc_id & u64::from(u32::MAX) == key >> 32
}

fn part_locator(snap: &WebA11ySnapshot, stable_key: u64) -> AiLocator {
    AiLocator::Part { stable_key, doc_id: snap.doc_id, dom_generation: snap.dom_generation }
}

/// Where an action's outcome goes while its sender still waits for it.
type Heard = Weak<Cell<Option<ax::ActionResult>>>;

fn hear(heard: &Heard, result: ax::ActionResult) {
    match heard.upgrade() {
        Some(outcome) => outcome.set(Some(result)),
        None if result != ax::ActionResult::Handled => log!("browser: the page did not take an accessibility action: {result:?}"),
        None => {}
    }
}

fn refuse(cx: &mut Cx, heard: &Heard, error: &AiActionError) {
    use ax::ActionResult as R;
    hear(heard, match error {
        AiActionError::CaptchaDetected { .. } | AiActionError::PermissionRequiresHuman { .. } => {
            // Only while the input that asked is being handled: a later one is not to blame.
            if heard.strong_count() > 0 { cx.refuse_injected_input(&error.to_string()); }
            R::Disabled
        }
        AiActionError::ElementDisabled { .. }
        | AiActionError::ElementNotEditable { .. }
        | AiActionError::ElementOccluded { .. } => R::Disabled,
        AiActionError::StaleElementRef { .. } | AiActionError::ElementNotFound { .. } => R::NoSuchNode,
        AiActionError::InvalidLocator { .. }
        | AiActionError::InvalidArgument { .. }
        | AiActionError::NavigationDisallowed { .. }
        | AiActionError::UnsupportedEngine { .. }
        | AiActionError::NotAuthorized { .. } => R::Unsupported,
    });
}

struct Edit {
    key: u64,
    range: std::ops::Range<usize>,
    replacement: String,
}

/// The focused field's text in the tab's last frame with `range` replaced.
fn edited_text(native: &NativeBackend, tab: TabId, range: std::ops::Range<usize>, replacement: &str) -> Result<String, &'static str> {
    let mut values = native.tabs.get(&tab).into_iter().flat_map(|t| t.paint_items()).filter_map(|item| match item {
        wt::DisplayItem::FormControl(control) => match &control.kind {
            wt::FormControlKind::TextInput { focused: true, password: false, value, .. } => Some(value),
            _ => None,
        },
        _ => None,
    });
    let value = values.next().ok_or("field does not expose a plain editable range")?;
    if values.next().is_some() || value.get(range.clone()).is_none() { return Err("invalid editable byte range"); }
    let mut text = value.clone();
    text.replace_range(range, replacement);
    Ok(text)
}

fn part_action(n: &WebA11yNode, snap: &WebA11ySnapshot, req: &ax::ActionRequest) -> Option<AiBrowserAction> {
    use ax::{ActionArg as Arg, Actions as A};
    let target = part_locator(snap, n.stable_key);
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
    read(
        "browser_result",
        "id=CALL",
        "The answer to a browser command that said {\"pending\":true,\"call\":CALL}: the page had not answered yet",
        |_| r#""id":{"type":"string"}"#,
        inspect,
    );
}

fn inspect(cx: &mut Cx, words: &[String], args: &[(String, String)]) -> Vec<String> {
    let command = words.first().map_or("", String::as_str);
    let tree = cx.widget_tree();
    let widget = tree.find_within(tree.root_uid(), ids!(webview));
    let result = widget.borrow_mut::<WebView>().map(|mut v| v.remote_command(cx, command, args));
    let result = match result.unwrap_or_else(|| Ok(ToolResult::unavailable("", "browser is not ready"))) {
        Ok(result) => result,
        Err(call) => return vec![obj(vec![("pending", Value::Bool(true)), ("call", s(call))]).to_json()],
    };
    if result.outcome.is_ok() {
        if result.call_id.starts_with("remote:browser_snapshot:") {
            vec![result.text]
        } else if result.data.is_empty() {
            vec![obj(vec![("ok", Value::Bool(true)), ("text", s(result.text))]).to_json()]
        } else {
            vec![result.data]
        }
    } else {
        vec![obj(vec![("err", s(result.text)), ("outcome", s(result.outcome.slug()))]).to_json()]
    }
}
