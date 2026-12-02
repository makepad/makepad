//! A hosted child's semantic endpoint. Clone `RemoteUi` onto a remote worker and call `dispatch`
//! there. The UI thread only applies messages and drains the outbound queue (via HostedApp).
use makepad_platform::{a11y_tree::{self as a11y, mirror::Mirror, ActionRequest, ActionResult}, makepad_hal::a11y::remote::{self, Backend, PointerEvent, Trees}};
use makepad_remote::{Req, Out};
use makepad_studio_protocol::{AppToStudio, StudioToApp};
use std::{collections::HashMap, sync::{Arc, Condvar, Mutex, MutexGuard, atomic::{AtomicU64, Ordering}}, time::{Duration, Instant}};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }
#[derive(Default)]
struct PendingInput<T> { result: Option<T>, refused: Option<String> }
impl<T> PendingInput<T> {
    fn refuse(&mut self, reason: &str) {
        if self.result.is_none() { self.refused.get_or_insert_with(|| reason.to_owned()); }
    }
}
#[derive(Default)]
struct State {
    mirror: Mirror,
    outgoing: Vec<StudioToApp>,
    actions: HashMap<u64, PendingInput<u8>>,
    types: HashMap<u64, PendingInput<()>>,
    reads: HashMap<u64, Option<u64>>,
    lookups: HashMap<u64, bool>,
    next_lookup: u32,
    consumers: u32,
    holds: u32,
    closed: bool,
}
struct Shared { state: Mutex<State>, changed: Condvar, snapshots: remote::Snapshots }
#[derive(Clone)]
pub struct RemoteUi(Arc<Shared>, Duration);

impl Default for RemoteUi {
    fn default() -> Self {
        Self(Arc::new(Shared { state: Mutex::new(State::default()), changed: Condvar::new(), snapshots: Mutex::new(HashMap::new()) }), Duration::from_secs(5))
    }
}
impl RemoteUi {
    /// Consumer thread only: the same ui grammar and answers as a standalone app.
    pub fn dispatch(&self, req: &Req, out: &mut Out) -> bool {
        if req.cmd != "ui" { return false; }
        // Backend::type_text has no timeout parameter. Give each dispatch its own act timeout.
        let timeout = req.get("timeout_ms").and_then(|value| value.parse().ok()).map(Duration::from_millis).unwrap_or(self.1);
        let command = Self(self.0.clone(), timeout);
        remote::dispatch(req, out, &command, &self.0.snapshots);
        true
    }
    pub fn trees(&self) -> Trees { <Self as Backend>::trees(self) }
    pub fn enable(&self, consumers: u32) {
        let mut state = lock(&self.0.state);
        state.consumers = consumers;
        let consumers = consumers | if state.holds > 0 { a11y::consumer::REMOTE } else { 0 };
        state.outgoing.push(StudioToApp::A11yState { consumers });
        drop(state);
        makepad_platform::SignalToUI::set_ui_signal();
    }
    pub fn send_action(&self, request: &ActionRequest, flags: u32) {
        let mut bytes = Vec::new(); a11y::wire::encode_action(request, &mut bytes);
        self.send(StudioToApp::A11yAction { bytes, flags });
    }
    fn send(&self, msg: StudioToApp) {
        lock(&self.0.state).outgoing.push(msg);
        makepad_platform::SignalToUI::set_ui_signal();
    }
    pub fn drain(&self) -> Vec<StudioToApp> {
        std::mem::take(&mut lock(&self.0.state).outgoing)
    }
    pub fn reset(&mut self) {
        { let mut state = lock(&self.0.state); state.closed = true; }
        self.0.changed.notify_all();
        *self = Self::default();
    }
    pub fn apply(&self, msg: &AppToStudio) -> bool {
        // Decode outside the shared lock: a remote reader never holds up parsing.
        let update = if let AppToStudio::A11yUpdate { bytes, .. } = msg {
            match a11y::wire::decode_update(bytes) {
                Ok(update) => Some(update),
                Err(e) => { makepad_platform::error!("{e}"); return true; }
            }
        } else { None };
        let mut state = lock(&self.0.state);
        match msg {
            AppToStudio::A11yUpdate { window, .. } => { state.mirror.apply(*window as u64, update.unwrap()); }
            AppToStudio::InputRefused { req, reason } => {
                if let Some(action) = state.actions.get_mut(req) {
                    action.refuse(reason);
                } else if let Some(typing) = state.types.get_mut(req) {
                    typing.refuse(reason);
                }
                return true;
            }
            AppToStudio::A11yActionDone { req, result } => { if let Some(action) = state.actions.get_mut(req) { action.result = Some(*result); } }
            AppToStudio::A11yTypeDone { req } => { if let Some(typing) = state.types.get_mut(req) { typing.result = Some(()); } }
            AppToStudio::A11yReadDone { req, user_seq } => { if let Some(slot) = state.reads.get_mut(req) { *slot = Some(*user_seq); } }
            AppToStudio::A11yLookupDone { req } => { if let Some(done) = state.lookups.get_mut(req) { *done = true; } }
            _ => return false,
        }
        drop(state); self.0.changed.notify_all(); true
    }
    fn wait<T>(&self, timeout: Duration, mut take: impl FnMut(&mut State) -> Option<T>) -> Result<T,String> {
        let deadline = Instant::now() + timeout;
        let mut state = lock(&self.0.state);
        loop {
            if let Some(value) = take(&mut state) { return Ok(value); }
            if state.closed { return Err("hosted child disconnected".into()); }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() { return Err("hosted ui timed out; inspect before retrying".into()); }
            state = self.0.changed.wait_timeout(state,left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
    fn read(&self, window: u64, present: bool, timeout: Duration) -> Result<u64,String> {
        let req = next();
        lock(&self.0.state).reads.insert(req, None);
        self.send(StudioToApp::A11yRead { req, window: window as usize, present });
        let result = self.wait(timeout, |s| s.reads.get(&req).copied().flatten());
        lock(&self.0.state).reads.remove(&req);
        result
    }
    fn start_type(&self, text: &str) -> u64 {
        let req = next();
        let mut state = lock(&self.0.state);
        state.types.insert(req, PendingInput::default());
        state.outgoing.push(StudioToApp::A11yType { req, text: text.into() });
        drop(state);
        makepad_platform::SignalToUI::set_ui_signal();
        req
    }
    fn wait_type(&self, req: u64, timeout: Duration) -> Result<(), String> {
        let reply = self.wait(timeout, |state| {
            let typing = state.types.get_mut(&req)?;
            typing.result?;
            Some(typing.refused.take().map_or(Ok(()), Err))
        });
        lock(&self.0.state).types.remove(&req);
        reply.map_err(|why| if why.starts_with("hosted ui timed out") { "type timed out; inspect before retrying".into() } else { why })?
    }
}
fn next() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1 << 63);
    NEXT.fetch_add(1, Ordering::Relaxed)
}
impl Backend for RemoteUi {
    fn activate(&self, _timeout: Duration) {
        let mut s = lock(&self.0.state);
        s.holds += 1;
        if s.holds == 1 {
            if s.consumers == 0 { s.mirror.trees.clear(); }
            let consumers = s.consumers | a11y::consumer::REMOTE;
            s.outgoing.push(StudioToApp::A11yState { consumers });
            drop(s);
            makepad_platform::SignalToUI::set_ui_signal();
        }
    }
    fn deactivate(&self) {
        let mut s = lock(&self.0.state);
        if s.holds == 0 { return; }
        s.holds -= 1;
        if s.holds == 0 {
            let consumers = s.consumers;
            s.outgoing.push(StudioToApp::A11yState { consumers });
            if consumers == 0 { s.mirror.trees.clear(); }
            drop(s);
            makepad_platform::SignalToUI::set_ui_signal();
        }
    }
    fn trees(&self) -> Trees {
        let mut trees = lock(&self.0.state).mirror.trees.iter().map(|(k,t)| (*k,t.clone())).collect::<Vec<_>>();
        trees.sort_by_key(|(k,_)| *k); trees
    }
    fn wait_change(&self, versions: &[(u64,u64)], timeout: Duration) {
        let _ = self.wait(timeout, |s| (s.mirror.trees.len() != versions.len() || versions.iter().any(|(k,v)| s.mirror.tree(*k).is_none_or(|t| t.updates != *v))).then_some(()));
    }
    fn lookup(&self, query: &str) -> u32 {
        let seq = {
            let mut state = lock(&self.0.state);
            state.next_lookup = state.next_lookup.wrapping_add(1).max(1);
            let seq = state.next_lookup;
            state.lookups.insert(seq as u64, false);
            seq
        };
        self.send(StudioToApp::A11yLookup { req: seq as u64, query: query.into() });
        seq
    }
    fn wait_lookup(&self, seq: u32, timeout: Duration) {
        let req = seq as u64;
        let _ = self.wait(timeout, |state| state.lookups.get(&req).copied().unwrap_or(false).then_some(()));
        lock(&self.0.state).lookups.remove(&req);
    }
    fn action(&self, _window: u64, mut request: ActionRequest, flags: u32, timeout: Duration) -> Result<ActionResult,String> {
        request.req = next();
        lock(&self.0.state).actions.insert(request.req, PendingInput::default());
        self.send_action(&request, flags);
        // one the child has not answered by then stays pending, for `wait_action`
        self.wait_action(request.req, timeout)?.ok_or_else(|| format!("action {} timed out; inspect before retrying", request.req))
    }
    fn wait_action(&self, req: u64, timeout: Duration) -> Result<Option<ActionResult>,String> {
        match self.wait(timeout, |s| {
            let Some(action) = s.actions.get_mut(&req) else { return Some(Err(format!("action {req}: no such pending action"))); };
            let result = action.result?;
            let reply = match action.refused.take() {
                Some(reason) => Err(reason),
                None => Ok(Some(ActionResult::from_u8(result))),
            };
            s.actions.remove(&req);
            Some(reply)
        }) {
            Ok(reply) => reply,
            Err(_) if !lock(&self.0.state).closed => Ok(None),
            Err(why) => { lock(&self.0.state).actions.remove(&req); Err(why) }
        }
    }
    fn present(&self, window: u64, timeout: Duration) -> Result<(),String> {
        // the same answer as a native window's, so a caller that waits on knows it
        self.read(window,true,timeout).map(|_| ()).map_err(|why| if why.starts_with("hosted ui timed out") { "presentation timed out; action may already be applied".into() } else { why })
    }
    fn user_seq(&self, window: u64) -> Result<u64,String> { self.read(window,false,Duration::from_secs(5)) }
    fn type_text(&self, _window: u64, text: &str) -> Result<(),String> {
        self.wait_type(self.start_type(text), self.1)
    }
    fn pointer(&self, _window: u64, _event: PointerEvent, _x: f64, _y: f64, _button: u32, _mods: u32) -> Result<(),String> {
        Err("a paced pointer sequence goes through the app's own window queue: ask the app's ui endpoint".into())
    }
    fn frames(&self, _window: u64) -> u64 { 0 }
    fn os_selfcheck(&self, _window: u64, _act: bool) -> Result<String,String> {
        Err("oscheck walks the OS tree of the app's own process: ask the app's ui endpoint".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_action_refusal_completes_only_the_matching_request() {
        let ui = RemoteUi::default();
        let start = || {
            let action = ActionRequest { req: 0, node: a11y::NodeId::widget(1), action: a11y::Actions::PRESS, arg: Default::default() };
            let pending = ui.action(0, action, makepad_platform::makepad_hal::input::MOD_INJECTED, Duration::ZERO);
            let messages = ui.drain();
            let [StudioToApp::A11yAction { bytes, .. }] = messages.as_slice() else { panic!("expected one hosted action"); };
            let req = a11y::wire::decode_action(bytes).unwrap().req;
            assert_eq!(pending, Err(format!("action {req} timed out; inspect before retrying")));
            req
        };
        let a = start();
        let b = start();
        assert_ne!(a, b);
        assert!(ui.apply(&AppToStudio::InputRefused { req: 0, reason: "unknown".into() }));
        assert!(!lock(&ui.0.state).actions.contains_key(&0), "an unsolicited refusal created a pending request");
        assert!(ui.apply(&AppToStudio::InputRefused { req: b, reason: "declined".into() }));
        assert_eq!(ui.wait_action(b, Duration::ZERO), Ok(None), "a refusal must wait for its done");
        for req in [a, b] {
            assert!(ui.apply(&AppToStudio::A11yActionDone { req, result: ActionResult::Handled as u8 }));
        }
        assert_eq!(ui.wait_action(a, Duration::ZERO), Ok(Some(ActionResult::Handled)));
        assert_eq!(ui.wait_action(b, Duration::ZERO), Err("declined".into()));
        assert!(lock(&ui.0.state).actions.is_empty(), "consuming the replies retires both requests");
    }

    #[test]
    fn hosted_type_waits_for_its_own_completion() {
        let ui = RemoteUi::default();
        let accepted = ui.start_type("accept");
        let refused = ui.start_type("refuse");
        let unanswered = ui.start_type("unanswered");
        assert!(matches!(ui.drain().as_slice(), [
            StudioToApp::A11yType { req: a, text: first },
            StudioToApp::A11yType { req: b, text: second },
            StudioToApp::A11yType { req: c, text: third },
        ] if (*a, *b, *c) == (accepted, refused, unanswered)
            && first == "accept" && second == "refuse" && third == "unanswered"));
        for req in [refused, unanswered] {
            assert!(ui.apply(&AppToStudio::InputRefused { req, reason: "declined".into() }));
        }
        for req in [accepted, refused] {
            assert!(ui.apply(&AppToStudio::A11yTypeDone { req }));
        }
        assert_eq!(ui.wait_type(accepted, Duration::ZERO), Ok(()));
        assert_eq!(ui.wait_type(refused, Duration::ZERO), Err("declined".into()));
        assert_eq!(ui.wait_type(unanswered, Duration::ZERO), Err("type timed out; inspect before retrying".into()));
    }

    #[test]
    fn a_hosted_lookup_is_acked_and_a_disconnect_ends_its_wait() {
        let mut ui = RemoteUi::default();
        let query = "name=SW1";
        let seq = ui.lookup(query);
        let req = seq as u64;
        assert_ne!(seq, 0, "a hosted lookup returns a nonzero sequence");
        let outgoing = ui.drain();
        assert!(matches!(outgoing.as_slice(), [StudioToApp::A11yLookup { req: sent, query: text }] if *sent == req && text == query), "the outbound queue holds exactly the lookup request and query");

        assert!(ui.apply(&AppToStudio::A11yLookupDone { req: req + 1 }), "lookup acknowledgements are handled by the semantic endpoint");
        {
            let state = lock(&ui.0.state);
            assert_eq!(state.lookups.get(&req), Some(&false), "an unrelated acknowledgement leaves the lookup pending");
            assert_eq!(state.lookups.len(), 1, "an unknown request acknowledgement adds no lookup entry");
        }
        assert!(ui.apply(&AppToStudio::A11yLookupDone { req }), "the matching lookup acknowledgement is handled");
        let started = Instant::now();
        ui.wait_lookup(seq, Duration::from_secs(10));
        assert!(started.elapsed() < Duration::from_secs(1), "an acknowledged lookup returns well before its timeout");
        assert!(!lock(&ui.0.state).lookups.contains_key(&req), "waiting consumes the acknowledged lookup entry");

        let closed = ui.clone();
        ui.reset();
        let seq = closed.lookup(query);
        assert_ne!(seq, 0, "a lookup on the disconnected clone still returns a nonzero sequence");
        let started = Instant::now();
        closed.wait_lookup(seq, Duration::from_secs(10));
        assert!(started.elapsed() < Duration::from_secs(1), "a disconnected clone ends its lookup wait immediately");
        assert!(!lock(&closed.0.state).lookups.contains_key(&(seq as u64)), "disconnect cleanup removes the pending lookup entry");
    }
}
