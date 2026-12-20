use crate::*;
use makepad_ai_services::wire::Risk;
use makepad_web_runtime::{HostEventKind, a11y_diff::compute_diff};
use std::time::Instant;

#[derive(Clone, Debug)]
pub struct SanitizedConsoleEntry {
    pub level: u8,
    pub message: Tainted<String>,
}

#[derive(Clone, Debug)]
pub enum SanitizedNetEntry {
    Navigation(Tainted<String>),
    Inflight(usize),
    LoadFinished,
}

#[derive(Clone, Debug)]
pub struct PendingPromptSummary {
    pub id: u64,
    pub kind: wt::AiPermissionKind,
    pub origin: Tainted<String>,
}

pub use makepad_web_runtime::HistoryAction;

/// Only a trusted host can traverse its own history. In particular a client
/// cannot supply a replacement URL for an entry.
pub trait HistoryHost: BrowserHost {
    fn history(&self, t: &TargetAddress, action: HistoryAction) -> Result<(), HostError>;
}

impl<const I: bool> HistoryHost for BrowserContext<I> {
    fn history(&self, t: &TargetAddress, action: HistoryAction) -> Result<(), HostError> {
        self.history(t.context_id, t.tab_id, t.frame_id, t.doc_incarnation, action,
            |url| t.session_id.0.policy.check(url).is_ok())
    }
}

#[derive(Debug)]
pub enum ActionOutcome {
    Batch(wt::AiBatchResult),
    WebMcp(wt::webmcp::WebMcpOutcome),
    Navigated,
    History(HistoryAction),
}

#[derive(Debug)]
pub struct ActionEffectBundle {
    pub target: TargetAddress,
    pub outcome: ActionOutcome,
    pub before_url: Tainted<String>,
    pub after_url: Tainted<String>,
    pub navigated: bool,
    pub dom_diff: Option<wt::WebA11yDiff>,
    pub console_delta: Vec<SanitizedConsoleEntry>,
    pub network_delta: Vec<SanitizedNetEntry>,
    pub downloads: Vec<u64>,
    pub opened_tabs: Vec<TabId>,
    pub pending_prompts: Vec<PendingPromptSummary>,
    pub settled: Option<bool>,
    pub elapsed_ms: u64,
}

/// Passed only to the caller's trusted confirmation handler. Never derived
/// from a field like `approved` in a tool request.
pub struct Approval<'a> {
    pub target: &'a TargetAddress,
    pub risk: Risk,
    pub webmcp: Option<&'a wt::webmcp::WebMcpToolDescriptor>,
    pub grant: Option<&'a wt::AiActionGrant>,
    pub destination: Option<&'a str>,
    pub history: Option<HistoryAction>,
}

pub(crate) struct Before {
    start: Instant,
    seq: u64,
    was_root: bool,
    snapshot: wt::WebA11ySnapshot,
}

impl<H: BrowserHost> AgentEngine<H> {
    pub(crate) fn before(&self, t: &TargetAddress) -> Result<Before, Error> {
        let start = Instant::now();
        let was_root = self.validate(t)?.root_frame_id == t.frame_id;
        let snapshot = self.host.a11y_snapshot(t.context_id, t.tab_id, t.frame_id, Default::default())?;
        let (seq, _) = self.host.poll_events(t.context_id, 0, 0)?;
        Ok(Before { start, seq, was_root, snapshot })
    }

    pub(crate) fn finish(&self, t: &TargetAddress, before: Before, outcome: ActionOutcome) -> Result<ActionEffectBundle, Error> {
        let (ctx, tab) = (t.context_id, t.tab_id);
        let target = match self.validate(t) {
            Ok(_) => t.clone(),
            Err(Error::Stale) if before.was_root => self.root(&t.session_id, tab)?,
            Err(error) => return Err(error),
        };
        let frame = target.frame_id;
        // URL, permissions and DOM must all come from one site turn. A timer
        // can mutate the page between any two synchronous control queries.
        let after = self.host.a11y_snapshot(ctx, tab, frame, Default::default())?;
        let (_, events) = self.host.poll_events(ctx, before.seq, usize::MAX)?;
        self.validate(&target)?;
        let navigated = target != *t || before.snapshot.url != after.url
            || matches!(&outcome, ActionOutcome::Batch(b) if b.navigated);
        let mut bundle = ActionEffectBundle {
            before_url: Tainted::url(&before.snapshot.url), after_url: Tainted::url(&after.url),
            navigated, dom_diff: Some(compute_diff((target == *t).then_some(&before.snapshot), &after)),
            target, outcome, settled: None, console_delta: Vec::new(), network_delta: Vec::new(),
            downloads: Vec::new(), opened_tabs: Vec::new(),
            pending_prompts: after.security_notices.into_iter().filter_map(|notice| match notice {
                wt::AiSecurityNotice::PermissionPromptPending { prompt_id, kind, origin } =>
                    Some(PendingPromptSummary { id: prompt_id, kind, origin: Tainted::url(&origin) }),
                wt::AiSecurityNotice::CaptchaDetected { .. } => None,
            }).collect(),
            elapsed_ms: before.start.elapsed().as_millis() as u64,
        };
        for event in events {
            if event.context_id != ctx { continue; }
            match event.kind {
                HostEventKind::ConsoleMessage { tab_id, frame_id, level, message }
                    if tab_id == tab && (frame_id == frame || frame_id == t.frame_id) =>
                    bundle.console_delta.push(SanitizedConsoleEntry { level, message: Tainted::text(&message) }),
                HostEventKind::NavigationCommitted { tab_id, frame_id, url, .. } if tab_id == tab && frame_id == frame =>
                    bundle.network_delta.push(SanitizedNetEntry::Navigation(Tainted::url(&url))),
                HostEventKind::LoadFinished { tab_id, frame_id, .. } if tab_id == tab && frame_id == frame =>
                    bundle.network_delta.push(SanitizedNetEntry::LoadFinished),
                HostEventKind::NetworkActivityChanged { tab_id, inflight } if tab_id == tab =>
                    bundle.network_delta.push(SanitizedNetEntry::Inflight(inflight)),
                HostEventKind::PopupOpened { opener_tab, new_tab, .. } if opener_tab == tab =>
                    bundle.opened_tabs.push(new_tab),
                HostEventKind::DownloadEvent { tab_id, download_id, .. } if tab_id == tab =>
                    bundle.downloads.push(download_id),
                _ => {}
            }
        }
        Ok(bundle)
    }

    pub fn act(&self, t: &TargetAddress, action: wt::AiBrowserAction, confirm: impl FnMut(Approval<'_>) -> bool)
        -> Result<ActionEffectBundle, Error>
    {
        self.batch(t, &[action], confirm)
    }

    pub fn batch(&self, t: &TargetAddress, actions: &[wt::AiBrowserAction], confirm: impl FnMut(Approval<'_>) -> bool)
        -> Result<ActionEffectBundle, Error>
    {
        self.run_batch(t, actions, true, confirm)
    }

    pub(crate) fn run_batch(&self, t: &TargetAddress, actions: &[wt::AiBrowserAction], stop_on_error: bool,
        mut confirm: impl FnMut(Approval<'_>) -> bool) -> Result<ActionEffectBundle, Error>
    {
        if actions.is_empty() { return Err(Error::Invalid("empty batch")); }
        let _guard = self.begin(t)?;
        self.validate(t)?;
        let (ctx, tab, frame) = (t.context_id, t.tab_id, t.frame_id);
        // Bind all identities before the first change. Re-granting after a
        // change could authorize a different node matching the same selector.
        let grants = self.host.a11y_grant(ctx, tab, frame, actions)?;
        if grants.len() != actions.len() { return Err(Error::Denied); }
        let before = self.before(t)?;
        let mut batch = wt::AiBatchResult {
            results: Vec::new(), completed: 0, navigated: false, stopped_early: false, diff: None,
        };
        for (index, item) in grants.into_iter().enumerate() {
            let outcome = match item {
                Err(error) => Err(error),
                Ok(grant) => {
                    let allowed = grant.scope.context_id == u128::from(ctx.0) && grant.scope.tab_id == tab.0
                        && grant.doc_incarnation == t.doc_incarnation.0 && grant.action == actions[index]
                        && t.session_id.0.policy.risk(&grant).is_ok_and(|risk| {
                            confirm(Approval { target: t, webmcp: None, grant: Some(&grant), risk, destination: None, history: None })
                        });
                    if !allowed || self.validate(t).is_err() {
                        Err(wt::AiActionError::NotAuthorized { detail: "approval denied or stale".into() })
                    } else {
                        // The site resolves again and checks the generational
                        // handle at dispatch, including focus and URL changes.
                        match self.host.a11y_execute_granted(ctx, tab, frame, &grant) {
                            Err(HostError::NotAuthorized(_)) =>
                                Err(wt::AiActionError::NotAuthorized { detail: "grant expired".into() }),
                            result => result?,
                        }
                    }
                }
            };
            if !mcp::note(&mut batch, index, outcome, stop_on_error) {
                batch.stopped_early = index + 1 < actions.len();
                break;
            }
        }
        self.finish(t, before, ActionOutcome::Batch(batch))
    }

    pub fn navigate(&self, t: &TargetAddress, url: &str, confirm: impl FnOnce(Approval<'_>) -> bool)
        -> Result<ActionEffectBundle, Error>
    {
        self.navigate_with_wait(t, url, None, confirm)
    }

    pub fn navigate_with_wait(&self, t: &TargetAddress, url: &str, settle: Option<wt::AiSettleOptions>,
        confirm: impl FnOnce(Approval<'_>) -> bool) -> Result<ActionEffectBundle, Error>
    {
        let _guard = self.begin(t)?;
        t.session_id.0.policy.check(url)?;
        let before = self.before(t)?;
        if !before.was_root { return Err(Error::Denied); }
        if !confirm(Approval { target: t, webmcp: None, risk: Risk::Destructive, grant: None, destination: Some(url), history: None }) {
            return Err(Error::Denied);
        }
        self.validate(t)?;
        self.host.navigate(t.context_id, t.tab_id, url.into())?;
        let settled = if let Some(options) = settle {
            let root = self.root(&t.session_id, t.tab_id)?;
            Some(self.wait(&root, WaitCondition::Page(wt::AiWaitCondition::Settled), options)?.matched)
        } else { None };
        let mut effects = self.finish(t, before, ActionOutcome::Navigated)?;
        effects.settled = settled;
        Ok(effects)
    }
}

impl<H: HistoryHost> AgentEngine<H> {
    pub fn history(&self, t: &TargetAddress, action: HistoryAction, confirm: impl FnOnce(Approval<'_>) -> bool)
        -> Result<ActionEffectBundle, Error>
    {
        self.traverse(t, action, confirm, H::history)
    }
}

impl<H: BrowserHost> AgentEngine<H> {
    pub(crate) fn traverse(&self, t: &TargetAddress, action: HistoryAction, confirm: impl FnOnce(Approval<'_>) -> bool,
        send: fn(&H, &TargetAddress, HistoryAction) -> Result<(), HostError>) -> Result<ActionEffectBundle, Error>
    {
        let _guard = self.begin(t)?;
        let before = self.before(t)?;
        if !before.was_root { return Err(Error::Denied); }
        if !confirm(Approval { target: t, webmcp: None, risk: Risk::Destructive, grant: None, destination: None, history: Some(action) }) {
            return Err(Error::Denied);
        }
        self.validate(t)?;
        send(&self.host, t, action)?;
        self.finish(t, before, ActionOutcome::History(action))
    }
}
