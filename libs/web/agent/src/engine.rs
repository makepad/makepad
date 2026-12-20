use crate::*;
use makepad_web_runtime::{ContextDestroyReport, FrameTreeSnapshot, TabSummary};
use std::sync::{Arc, Weak, atomic::{AtomicBool, Ordering}};

#[derive(Debug)]
pub enum Error {
    Host(HostError),
    Invalid(&'static str),
    Denied,
    Stale,
    Busy,
    Unavailable(&'static str),
    Budget { minimum: usize },
    Teardown(ContextDestroyReport),
    Encoding(String),
}

impl From<HostError> for Error {
    fn from(error: HostError) -> Self { Self::Host(error) }
}

/// The session is a capability held by the service, never an id parsed from
/// page content. The host remains the only registry of tabs and contexts.
#[derive(Clone)]
pub struct AgentSessionId(pub(crate) Arc<Session>);

pub(crate) struct Session {
    owner: Weak<()>,
    pub id: ContextId,
    pub policy: EgressPolicy,
    pub viewport: wt::Size,
    pub wake: wait::Subscribers,
    pub mutating: AtomicBool,
}

impl AgentSessionId {
    pub fn context_id(&self) -> ContextId { self.0.id }
}

impl std::fmt::Debug for AgentSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AgentSessionId").field(&self.context_id()).finish()
    }
}

impl PartialEq for AgentSessionId {
    fn eq(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TargetAddress {
    pub session_id: AgentSessionId,
    pub context_id: ContextId,
    pub tab_id: TabId,
    pub frame_id: FrameId,
    pub doc_incarnation: DocIncarnation,
}

pub(crate) struct Mutation<'a>(&'a AtomicBool);
impl Drop for Mutation<'_> {
    fn drop(&mut self) { self.0.store(false, Ordering::Release); }
}

/// Blocking operations run on the caller's control worker. No registry lock
/// spans a host call, and independent sessions can run concurrently.
pub struct AgentEngine<H: BrowserHost> {
    pub(crate) host: H,
    owner: Arc<()>,
    pub webmcp: webmcp::WebMcpRegistry,
}

impl<H: BrowserHost> AgentEngine<H> {
    pub fn new(host: H) -> Self { Self { host, owner: Arc::new(()), webmcp: Default::default() } }

    /// The embedding application holds the browser authority, never the model.
    pub fn host(&self) -> &H { &self.host }

    pub(crate) fn bind(&self, id: ContextId, policy: EgressPolicy, viewport: wt::Size)
        -> Result<AgentSessionId, Error>
    {
        let session = Arc::new(Session {
            owner: Arc::downgrade(&self.owner), id, policy, viewport,
            wake: Default::default(), mutating: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&session);
        if let Err(error) = self.host.set_event_wake(id, Some(Arc::new(move || {
            if let Some(session) = weak.upgrade() { session.wake.notify(); }
        }))) {
            self.host.destroy_context(id)?;
            return Err(error.into());
        }
        Ok(AgentSessionId(session))
    }

    pub(crate) fn authorize(&self, session: &AgentSessionId, id: ContextId) -> Result<(), Error> {
        if id != session.context_id() || !session.0.owner.ptr_eq(&Arc::downgrade(&self.owner)) {
            return Err(Error::Denied);
        }
        Ok(())
    }

    pub(crate) fn begin<'a>(&self, t: &'a TargetAddress) -> Result<Mutation<'a>, Error> {
        self.authorize(&t.session_id, t.context_id)?;
        let gate = &t.session_id.0.mutating;
        if gate.swap(true, Ordering::Acquire) { return Err(Error::Busy); }
        Ok(Mutation(gate))
    }

    pub(crate) fn tab(&self, session: &AgentSessionId, id: ContextId, tab: TabId) -> Result<TabSummary, Error> {
        self.authorize(session, id)?;
        let summary = self.host.list_tabs(id)?.into_iter()
            .find(|t| t.context_id == id && t.tab_id == tab).ok_or(HostError::TabNotFound(tab))?;
        if summary.private_sign_in { return Err(HostError::PrivateTabRefused.into()); }
        if summary.crashed.is_some() { return Err(Error::Stale); }
        session.0.policy.check(&summary.url)?;
        Ok(summary)
    }

    pub fn target(&self, session: AgentSessionId, context_id: ContextId, tab_id: TabId, frame_id: FrameId)
        -> Result<TargetAddress, Error>
    {
        self.tab(&session, context_id, tab_id)?;
        // A control reply can precede the first paint. Subscribe before
        // draining the frame tree, using the host's cold-placement timeout.
        let (_subscription, wake) = session.0.wake.subscribe();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let tree = self.host.frame_tree(context_id, tab_id)?;
            if tree.context_id != context_id || tree.tab_id != tab_id { return Err(Error::Denied); }
            let node = tree.frames.iter().find(|f| f.frame_id == frame_id).ok_or(HostError::FrameNotFound(frame_id))?;
            session.0.policy.check(&node.url)?;
            if node.doc_incarnation.0 != 0 {
                return Ok(TargetAddress { session_id: session, context_id, tab_id, frame_id, doc_incarnation: node.doc_incarnation });
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() || wake.recv_timeout(left).is_err() { return Err(Error::Unavailable("no document committed")); }
            self.tab(&session, context_id, tab_id)?;
        }
    }

    pub(crate) fn root(&self, session: &AgentSessionId, tab: TabId) -> Result<TargetAddress, Error> {
        let id = session.context_id();
        let summary = self.tab(session, id, tab)?;
        self.target(session.clone(), id, tab, summary.root_frame_id)
    }

    pub(crate) fn validate(&self, t: &TargetAddress) -> Result<FrameTreeSnapshot, Error> {
        self.tab(&t.session_id, t.context_id, t.tab_id)?;
        let tree = self.host.frame_tree(t.context_id, t.tab_id)?;
        let frame = tree.frames.iter().find(|f| f.frame_id == t.frame_id).ok_or(Error::Stale)?;
        if tree.context_id != t.context_id || tree.tab_id != t.tab_id || frame.doc_incarnation != t.doc_incarnation {
            return Err(Error::Stale);
        }
        t.session_id.0.policy.check(&frame.url)?;
        Ok(tree)
    }

    pub(crate) fn validate_frames<'a>(&self, t: &TargetAddress, targets: impl Iterator<Item = &'a TargetAddress>)
        -> Result<(), Error>
    {
        let tree = self.validate(t)?;
        let frames: std::collections::HashMap<_, _> = tree.frames.iter().map(|f| (f.frame_id, f)).collect();
        for target in targets {
            let frame = frames.get(&target.frame_id).ok_or(Error::Stale)?;
            if frame.doc_incarnation != target.doc_incarnation { return Err(Error::Stale); }
            t.session_id.0.policy.check(&frame.url)?;
        }
        Ok(())
    }

    pub fn close_tab(&self, t: &TargetAddress) -> Result<(), Error> {
        let _guard = self.begin(t)?;
        if self.validate(t)?.root_frame_id != t.frame_id { return Err(Error::Denied); }
        Ok(self.host.close_tab(t.context_id, t.tab_id)?)
    }
}

use makepad_ai_services::wire::{ServiceCall, ToolResult, Risk, MAX_RESULT_BYTES, MAX_RESULT_IMAGE_BYTES};
use makepad_strict_json::{obj, s, Value};
use makepad_web_runtime::HostEventKind;

/// One authenticated connection. The transport provides its image wire codec.
/// Continuations are held here, never shared across model connections.
pub struct HeadlessConnection<'a, H: BrowserHost> {
    engine: &'a AgentEngine<H>,
    session: AgentSessionId,
    base64: fn(&[u8]) -> String,
    last: Option<(TargetAddress, u64)>,
    pending: Option<(TargetAddress, SnapshotCursor)>,
    serial: u64,
    history: Option<fn(&H, &TargetAddress, HistoryAction) -> Result<(), HostError>>,
}

impl<'a, H: BrowserHost> HeadlessConnection<'a, H> {
    pub fn new(engine: &'a AgentEngine<H>, session: AgentSessionId, base64: fn(&[u8]) -> String) -> Self {
        Self { engine, session, base64, last: None, pending: None, serial: 0, history: None }
    }

    pub fn with_history(mut self) -> Self where H: HistoryHost {
        self.history = Some(H::history);
        self
    }

    pub fn call(&mut self, call: &ServiceCall, confirm: impl FnMut(Approval<'_>) -> bool) -> ToolResult {
        let id = &call.call_id;
        let args = match mcp::Args::parse_targeted(call) {
            Ok(args) => args,
            Err(refusal) => return refusal,
        };
        match self.dispatch(call, args, confirm) {
            Ok(reply) => reply,
            Err(Error::Denied | Error::Host(HostError::PrivateTabRefused | HostError::NotAuthorized(_))) =>
                ToolResult::denied(id, "browser access denied"),
            Err(Error::Invalid(reason)) => ToolResult::refused(id, reason),
            Err(Error::Unavailable(reason)) => ToolResult::unavailable(id, reason),
            Err(Error::Stale) => ToolResult::refused(id, "the target changed, request a new snapshot"),
            Err(Error::Busy) => ToolResult::unavailable(id, "another action is in progress"),
            Err(Error::Budget { minimum }) => ToolResult::refused(id, format!("increase the capture or page budget to at least {minimum}")),
            Err(_) => ToolResult::failed(id, "browser request failed"),
        }
    }

    fn dispatch(&mut self, call: &ServiceCall, args: mcp::Args, mut confirm: impl FnMut(Approval<'_>) -> bool)
        -> Result<ToolResult, Error>
    {
        let (engine, id) = (self.engine, &call.call_id);
        if call.tool == "webmcp_list" {
            let ctx = ContextId(args.uint("context_id").ok_or(Error::Denied)?);
            engine.authorize(&self.session, ctx)?;
            let tab = TabId(args.uint("tab_id").ok_or(Error::Denied)?);
            let root = engine.root(&self.session, tab)?;
            let tools = engine.webmcp_list(&root, args.uint("frame_id").map(FrameId))?;
            return Ok(mcp::webmcp_list_reply(id, ctx, tab, tools));
        }
        let t = args.target(engine, self.session.clone())?;
        let (ctx, tab, frame) = (t.context_id, t.tab_id, t.frame_id);
        let last = self.last.as_ref().filter(|(target, _)| *target == t).map(|(_, n)| *n);
        let invalid = |_| Error::Invalid("invalid or incomplete tool arguments");
        let tool = call.tool.as_str();
        let reply = match tool {
            "page" => mcp::page_reply(id, &mcp::page_json(&engine.host.a11y_page_state(ctx, tab, frame)?)),
            "tabs" => {
                let tabs = engine.host.list_tabs(ctx)?.into_iter().filter(|tab| tab.context_id == ctx
                    && !tab.private_sign_in && self.session.0.policy.check(&tab.url).is_ok()).map(|tab| obj(vec![
                    ("tab_id", mcp::integer(tab.tab_id.0)), ("frame_id", mcp::integer(tab.root_frame_id.0)),
                    ("url", s(mcp::display_url(&tab.url))), ("title", s(Tainted::text(&tab.title).0)),
                ])).collect();
                mcp::ok(id, obj(vec![("untrusted_content", Value::Bool(true)), ("tabs", Value::Arr(tabs))]), "tabs")
            }
            "snapshot" => {
                let page = if let Some(serial) = args.uint("cursor") {
                    let Some((target, _)) = &self.pending else { return Err(Error::Stale) };
                    if serial != self.serial || *target != t { return Err(Error::Stale); }
                    engine.continue_snapshot(self.pending.take().unwrap().1)?
                } else {
                    let mut options = args.snapshot_options(last).map_err(invalid)?;
                    options.max_bytes = options.max_bytes.min(MAX_RESULT_BYTES);
                    engine.snapshot(&t, options)?
                };
                self.serial = self.serial.checked_add(1).ok_or(Error::Stale)?;
                self.last = Some((t.clone(), page.snapshot_id));
                self.pending = page.next.map(|next| (t.clone(), next));
                let metadata = obj(vec![
                    ("snapshot_id", mcp::integer(page.snapshot_id)),
                    ("cursor", mcp::optional(self.pending.as_ref(), |_| mcp::integer(self.serial))),
                    ("truncated_options", mcp::integer(page.truncated_options as u64)),
                    ("omitted_nodes", mcp::integer(page.omitted_nodes as u64)),
                ]);
                ToolResult::ok(id, page.body.0, "page accessibility").with_data(metadata.to_json())
            }
            "webmcp_call" => {
                if args.uint("expected_doc_incarnation") != Some(t.doc_incarnation.0) { return Err(Error::Stale); }
                let effects = engine.webmcp_call(&t, args.required("expected_origin").map_err(invalid)?,
                    args.required("name").map_err(invalid)?, args.0.get("arguments").ok_or(Error::Denied)?, confirm)?;
                return Ok(mcp::effect_reply(id, &effects, true));
            }
            "act" | "batch" => {
                let actions = args.actions(tool, last).map_err(invalid)?;
                let effects = engine.run_batch(&t, &actions, args.flag("stop_on_error", true), confirm)?;
                return Ok(mcp::effect_reply(id, &effects, tool == "act"));
            }
            "navigate" => {
                let url = args.required("url").map_err(invalid)?;
                let settle = if args.flag("wait_settled", false) { Some(args.wait().map_err(invalid)?.1) } else { None };
                let effects = engine.navigate_with_wait(&t, url, settle, confirm)?;
                let reply = mcp::effect_reply(id, &effects, true);
                if effects.settled == Some(false) {
                    return Ok(ToolResult::timed_out(id, "navigation requested, page still settling").with_data(reply.data));
                }
                return Ok(reply);
            }
            "history" => {
                let action = match args.string("op") {
                    Some("back") => HistoryAction::Back,
                    Some("forward") => HistoryAction::Forward,
                    Some("reload") => HistoryAction::Reload,
                    Some("stop") => HistoryAction::Stop,
                    _ => return Err(Error::Invalid("unknown history action")),
                };
                let send = self.history.ok_or(Error::Unavailable("host history commands unavailable"))?;
                let effects = engine.traverse(&t, action, confirm, send)?;
                return Ok(mcp::effect_reply(id, &effects, true));
            }
            "new_tab" | "close_tab" => {
                let url = args.string("url");
                if let Some(dest) = url { self.session.0.policy.check(dest)?; }
                if !confirm(Approval { target: &t, webmcp: None, risk: Risk::Destructive, grant: None, destination: url, history: None }) {
                    return Err(Error::Denied);
                }
                engine.validate(&t)?;
                if let Some(url) = url {
                    let new = engine.open_tab(&self.session, url)?;
                    mcp::ok(id, obj(vec![("tab_id", mcp::integer(new.tab_id.0)), ("frame_id", mcp::integer(new.frame_id.0))]), "tab opened")
                } else {
                    engine.close_tab(&t)?;
                    self.last = None;
                    self.pending = None;
                    return Ok(ToolResult::ok(id, "closed", "tab closed"));
                }
            }
            "wait" => {
                let (condition, options) = args.wait().map_err(invalid)?;
                let report = engine.wait(&t, condition, options)?;
                if !report.matched { return Ok(ToolResult::timed_out(id, "condition pending")); }
                mcp::ok(id, obj(vec![("matched", Value::Bool(true)), ("elapsed_ms", mcp::integer(report.elapsed_ms)),
                    ("settled", Value::Bool(report.status.is_quiet(options.ignore_continuous_anims)))]), "condition matched")
            }
            "screenshot" => {
                let mut options = args.screenshot_options(last).map_err(invalid)?;
                options.max_bytes = options.max_bytes.min(MAX_RESULT_IMAGE_BYTES / 4 * 3);
                let shot = engine.screenshot(&t, &options)?;
                let mut reply = mcp::ok(id, obj(vec![
                    ("width", mcp::integer(shot.picture.width.into())), ("height", mcp::integer(shot.picture.height.into())),
                    ("contrast", Value::Arr(shot.contrast.iter().map(|c| obj(vec![
                        ("ref", s(&c.tag)), ("ratio", Value::F64(c.ratio)),
                    ])).collect())),
                ]), "page screenshot");
                reply.images.push((self.base64)(&shot.png));
                reply
            }
            "console_tail" => {
                let (_, events) = engine.host.poll_events(ctx, args.uint("since_seq").unwrap_or(0), usize::MAX)?;
                let mut entries: Vec<_> = events.into_iter().rev().filter_map(|e| match e.kind {
                    HostEventKind::ConsoleMessage { tab_id, frame_id, level, message }
                        if e.context_id == ctx && tab_id == tab && frame_id == frame
                            && u64::from(level) >= args.uint("min_level").unwrap_or(0) =>
                        Some(mcp::console_json(e.seq, level, &message)),
                    _ => None,
                }).take(args.uint("limit").unwrap_or(u64::MAX) as usize).collect();
                entries.reverse();
                mcp::tail_reply(id, entries, "console")
            }
            "network_tail" => return Err(Error::Unavailable("host request log unavailable")),
            _ => return Err(Error::Invalid("unrecognized tool")),
        };
        engine.validate(&t)?;
        Ok(reply)
    }
}
