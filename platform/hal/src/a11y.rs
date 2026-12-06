//! Semantic trees shared by native adapters, remote inspection and automation.
//! The UI only applies updates and completes requests; waits belong to consumer threads.
use crate::{lock, Hal};
use makepad_a11y::{
    consumer,
    mirror::{Mirror, Tree},
    ActionRequest, ActionResult, Notification, TreeUpdate,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

#[cfg(not(target_arch = "wasm32"))]
pub mod remote;

pub const COMMANDS: &[(&str, &str, &str)] = &[
    ("ui", "[q=QUERY] [node=ID] [depth=N] [w=SESSION:WINDOW] [json=1] [app=NAME_OR_ID] [machine=TAB]", "semantic tree: role, name, state, bounds and actions"),
    ("ui find", "[q=QUERY|role=ROLE name=NAME state=STATE path=PATH] [nth=N] [w=] [json=1] [app=NAME_OR_ID] [machine=TAB]", "matching node lines and count; nth is zero-based"),
    ("ui act", "node=ID|q=QUERY ACTION [v=VALUE] [t=TEXT] [from= to=] [dx= dy=] [ms=1000 hz=120 legs=1 x= y= b=0 mods=shift+ctrl] [name=CUSTOM] [nth=] [w=] [wait=1] [if_user_seq=] [json=1] [app=NAME_OR_ID] [machine=TAB]", "action result and resulting node; wait=1 includes presentation; ACTION drag: a real pointer drag of dx,dy at hz over ms (legs traversals, press at x,y from the node's corner, default its centre), answering the frames presented meanwhile (per_2s_min, gap_ms)"),
    ("ui type", "node=ID|q=QUERY t=TEXT [from= to=] [nth=] [w=] [if_user_seq=] [json=1] [app=NAME_OR_ID] [machine=TAB]", "focus then replace the selection; raw typing only for nodes without a text action"),
    ("ui wait", "q=QUERY [gone=1|changed=1|count=N] [timeout_ms=5000] [w=] [json=1] [app=NAME_OR_ID] [machine=TAB]", "matching nodes and elapsed ms when the condition holds; timeout is an error"),
    ("ui snap", "name=NAME [w=] [json=1] [app=NAME_OR_ID] [machine=TAB]", "save a named semantic tree snapshot"),
    ("ui diff", "a=NAME [b=now|NAME] [w=] [json=1] [app=NAME_OR_ID] [machine=TAB]", "semantic changes: added, removed and changed nodes"),
    ("ui speak", "[since=N] [node=ID] [w=] [json=1] [app=NAME_OR_ID] [machine=TAB]", "screen-reader announcement text and next sequence number"),
    ("ui lint", "[w=] [json=1] [app=NAME_OR_ID] [machine=TAB]", "accessibility issues and count"),
    ("ui oscheck", "[w=] [act=1] [json=1] [app=NAME_OR_ID] [machine=TAB]", "OS accessibility walk compared with the mirror: mismatches first"),
];

/// The OS adapter's in-process self-check: walks `window_key`'s tree through the OS accessibility API
/// the way an assistive technology would and reports mismatches against the mirror (token-lean text);
/// `act` also performs one action through the OS API. Each adapter registers it when it starts.
pub type OsSelfCheck = fn(window_key: u64, act: bool) -> String;

/// The person's native input to this process, counted: the platform advances it at each input
/// (its remote activity ledger), and a check of a sequence (an act's, `if_user_seq`) reads it on
/// its own thread, never through the UI thread: it waits for nothing while the app is busy.
static USER_SEQ: AtomicU64 = AtomicU64::new(0);

/// The person's native input so far (`USER_SEQ`). An op: the count lives with the HAL's code.
#[relax_api::relax_api]
pub fn user_seq() -> u64 {
    USER_SEQ.load(Ordering::Acquire)
}

/// The person gave this process native input (`USER_SEQ`). An op, as `user_seq`.
#[relax_api::relax_api]
pub fn note_user_input() {
    USER_SEQ.fetch_add(1, Ordering::Release);
}

fn os_selfcheck() -> &'static OnceLock<OsSelfCheck> {
    static CHECK: OnceLock<OsSelfCheck> = OnceLock::new();
    &CHECK
}

#[cfg_attr(makepad_os, allow(dead_code))]
pub(crate) fn set_os_selfcheck(f: OsSelfCheck) {
    let _ = os_selfcheck().set(f);
}

#[cfg_attr(makepad_os, allow(dead_code))]
type SelfCheckActions = HashMap<(u64, makepad_a11y::NodeId, makepad_a11y::Actions), usize>;

#[cfg_attr(makepad_os, allow(dead_code))]
fn pending_self_checks() -> &'static Mutex<SelfCheckActions> {
    // Keep each announcement until delivery, even after a timeout. An undelivered check can only cause one later matching press to be refused.
    // A simultaneous screen-reader press on the same target and action can take the entry, leaving the check's press local.
    static PENDING: OnceLock<Mutex<SelfCheckActions>> = OnceLock::new();
    PENDING.get_or_init(Default::default)
}

#[cfg_attr(makepad_os, allow(dead_code))]
pub(crate) fn announce_self_check(window: u64, node: makepad_a11y::NodeId, action: makepad_a11y::Actions) {
    *lock(pending_self_checks()).entry((window, node, action)).or_default() += 1;
}

#[cfg_attr(makepad_os, allow(dead_code))]
pub(crate) fn inject_os_action(window: u64, request: ActionRequest) -> u64 {
    let key = (window, request.node, request.action);
    let flags = {
        let mut pending = lock(pending_self_checks());
        if let Some(count) = pending.get_mut(&key) {
            *count -= 1;
            if *count == 0 { pending.remove(&key); }
            crate::input::MOD_INJECTED
        } else {
            0
        }
    };
    inject_action(window, request, flags)
}

fn consumer_bits() -> &'static AtomicU32 {
    static BITS: OnceLock<AtomicU32> = OnceLock::new();
    BITS.get_or_init(|| {
        AtomicU32::new(if relax_api::env::var("MAKEPAD_A11Y").as_deref() == Ok("1") {
            consumer::TEST
        } else {
            0
        })
    })
}
#[relax_api::relax_api]
pub fn consumers() -> u32 {
    consumer_bits().load(Ordering::Acquire)
}

#[derive(Default)]
struct Holds {
    counts: [u32; 32],
    pending: Option<(u32, Vec<u32>)>,
}
impl Holds {
    fn drop_session(&mut self, session: u32) {
        if let Some((_, sessions)) = &mut self.pending {
            sessions.retain(|sid| *sid != session);
            if sessions.is_empty() {
                self.pending = None;
            }
        }
    }
}

/// Process-wide request holds. Lock order: HAL state, holds, then mirrors.
fn holds() -> &'static Mutex<Holds> {
    static HOLDS: OnceLock<Mutex<Holds>> = OnceLock::new();
    HOLDS.get_or_init(|| {
        let mut holds = Holds::default();
        // MAKEPAD_A11Y's initial TEST bit is a permanent hold.
        holds.counts[consumer::TEST.trailing_zeros() as usize] = u32::from(consumers() & consumer::TEST != 0);
        Mutex::new(holds)
    })
}

pub fn window_key(session: u32, window: u32) -> u64 {
    ((session as u64) << 32) | window as u64
}

/// Hosted shells supply desktop placement separately from their input coordinates.
#[relax_api::relax_api(loader = "the HAL's hosted shells place a window's accessibility tree on the desktop: JIT code has no use for it")]
pub fn set_screen_origin(key: u64, origin: Option<(f32, f32)>) {
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    crate::backend::linux::atspi::geometry(key, origin.filter(|(x,y)| x.is_finite() && y.is_finite()));
    #[cfg(not(all(target_os = "linux", not(makepad_os))))]
    let _ = (key, origin);
}
#[relax_api::relax_api(loader = "the HAL's shells tell the accessibility backend which window is active: JIT code has no use for it")]
pub fn set_window_active(key: u64, active: bool) {
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    crate::backend::linux::atspi::focus(key, active);
    #[cfg(not(all(target_os = "linux", not(makepad_os))))]
    let _ = (key, active);
}

/// Every session's window trees, keyed by [`window_key`]. Its own short-held lock, apart from the HAL
/// state, so OS accessibility callbacks (any thread, re-entrant from inside the OS's event loop) read it
/// without touching the HAL. Lock order: HAL state, holds, then mirrors. Never take holds or
/// call into the OS or the HAL while holding mirrors.
fn mirrors() -> &'static Mutex<Mirror> {
    static MIRRORS: OnceLock<Mutex<Mirror>> = OnceLock::new();
    MIRRORS.get_or_init(|| Mutex::new(Mirror::default()))
}

/// Applies a window's update; returns its notifications for the backend's adapter.
pub(crate) fn apply_update(session: u32, window: u32, update: TreeUpdate) -> Vec<Notification> {
    lock(mirrors()).apply(window_key(session, window), update)
}

fn refusals_by_window() -> &'static Mutex<HashMap<u64, (u64, String)>> {
    static REFUSALS: OnceLock<Mutex<HashMap<u64, (u64, String)>>> = OnceLock::new();
    REFUSALS.get_or_init(Default::default)
}

pub(crate) fn input_refused(window: u64, reason: &str) {
    let mut refusals = lock(refusals_by_window());
    let (seq, last) = refusals.entry(window).or_default();
    *seq = seq.wrapping_add(1).max(1);
    reason.clone_into(last);
}

/// Acknowledges the session's lookup after its frame updates. As with `apply_update`,
/// `Hal::submit` wakes `wait_until` waiters through `Hal::finish` after the batch completes.
pub(crate) fn lookup_done(session: u32, seq: u32) {
    let mut holds = lock(holds());
    for (key, tree) in &mut lock(mirrors()).trees {
        if (*key >> 32) as u32 == session {
            tree.acknowledge_lookup(seq);
        }
    }
    if holds.pending.as_ref().is_some_and(|(s, _)| seq >= *s) {
        holds.drop_session(session);
    }
}

pub(crate) fn drop_window(session: u32, window: u32) {
    lock(refusals_by_window()).remove(&window_key(session, window));
    lock(mirrors()).drop_window(window_key(session, window));
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    crate::backend::linux::atspi::notify(window_key(session, window), &[]);
}

fn drop_session(session: u32) {
    lock(refusals_by_window()).retain(|key, _| (*key >> 32) as u32 != session);
    let mut holds = lock(holds());
    holds.drop_session(session);
    lock(mirrors()).trees.retain(|key, _| (key >> 32) as u32 != session);
    drop(holds);
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    crate::backend::linux::atspi::session_closed(session);
}

/// Reads one window's tree (`window_key(session, window)`). Keep `f` short.
pub(crate) fn with_tree<R>(key: u64, f: impl FnOnce(&Tree) -> R) -> Option<R> {
    lock(mirrors()).tree(key).map(f)
}

/// Reads every tree. Keep `f` short.
pub(crate) fn with_mirror<R>(f: impl FnOnce(&Mirror) -> R) -> R {
    f(&lock(mirrors()))
}

#[cfg_attr(makepad_os, allow(dead_code))]
pub(crate) fn request_consumer(bit: u32, on: bool) {
    request_consumer_in(Hal::global(), bit, on);
}

#[cfg_attr(makepad_os, allow(dead_code))]
pub(crate) fn request_consumer_in(hal: &Hal, bit: u32, on: bool) {
    // Serialize transitions with session creation so a newly opened session cannot miss one.
    let mut state = lock(&hal.state);
    let holds = lock(holds());
    let sessions = request_consumer_locked(&mut state, bit, on);
    drop(holds);
    drop(state);
    hal.sig.notify(&sessions);
}

fn request_consumer_locked(state: &mut crate::State, bit: u32, on: bool) -> Vec<u32> {
    let old = consumers();
    let new = if on { old | bit } else { old & !bit };
    if new == old {
        return Vec::new();
    }
    consumer_bits().store(new, Ordering::Release);
    let sessions = state.world.session_ids();
    for sid in &sessions {
        state
            .world
            .to_session(*sid, |q| q.a11y_state(u32::from(new != 0), new));
    }
    sessions
}

/// Holds one snapshot consumer bit, returning the activation's pending frame sequence.
pub(crate) fn hold_in(hal: &Hal, bit: u32) -> u32 {
    debug_assert!(bit.is_power_of_two());
    let mut state = lock(&hal.state);
    let mut holds = lock(holds());
    let was_off = consumers() == 0;
    let count = &mut holds.counts[bit.trailing_zeros() as usize];
    *count += 1;
    let mut sessions = if *count == 1 {
        request_consumer_locked(&mut state, bit, true)
    } else {
        Vec::new()
    };
    if was_off {
        let (seq, requested) = request_lookup_locked(&mut state, "");
        sessions = requested;
        let mirrors = lock(mirrors());
        let pending = sessions.iter().copied().filter(|sid| {
            mirrors.trees.keys().any(|key| (*key >> 32) as u32 == *sid)
        }).collect::<Vec<_>>();
        holds.pending = (!pending.is_empty()).then_some((seq, pending));
    }
    let seq = holds.pending.as_ref().map_or(0, |(seq, _)| *seq);
    drop(holds);
    drop(state);
    hal.sig.notify(&sessions);
    seq
}

pub(crate) fn release_in(hal: &Hal, bit: u32) {
    debug_assert!(bit.is_power_of_two());
    let mut state = lock(&hal.state);
    let mut holds = lock(holds());
    let count = &mut holds.counts[bit.trailing_zeros() as usize];
    if *count == 0 {
        eprintln!("[hal] error: accessibility consumer {bit} released without a hold");
        return;
    }
    *count -= 1;
    let sessions = if *count == 0 {
        request_consumer_locked(&mut state, bit, false)
    } else {
        Vec::new()
    };
    drop(holds);
    drop(state);
    hal.sig.notify(&sessions);
}

/// Consumer threads only: wait once for the activation, including overlapping requests.
pub(crate) fn wait_snapshot(hal: &Hal, seq: u32, timeout: Duration) {
    if seq == 0 || hal.wait_until(timeout, |_| {
        lock(holds()).pending.as_ref().is_none_or(|(pending, _)| *pending != seq)
    }) {
        return;
    }
    let state = lock(&hal.state);
    let mut holds = lock(holds());
    if holds.pending.as_ref().is_some_and(|(pending, _)| *pending == seq) {
        holds.pending = None;
    }
    drop(holds);
    drop(state);
    hal.sig.notify(&[]);
}

/// Consumer threads only, after [`hold_in`] returned `seq`: waits until every session's tree is
/// its app's as of this call. A hold that turned the builder on waits for its activation
/// ([`wait_snapshot`]). Over a builder already on (another consumer's, such as the OS adapter
/// while the desktop's accessibility bus is on), the mirror holds each session's last frame,
/// which misses what an event since changed with no frame yet: a window title set as a
/// worker answered, read by a client the moment it heard that answer. So each session with
/// a tree is asked for a snapshot acknowledgement. A tree that is still its app's answers at
/// once, with no frame (the platform's `Cx::a11y_lookup`); any other answers after the
/// frame that brings it up to date.
pub(crate) fn wait_current(hal: &Hal, seq: u32, timeout: Duration) {
    if seq != 0 {
        return wait_snapshot(hal, seq, timeout);
    }
    let mut state = lock(&hal.state);
    let (seq, sessions) = request_lookup_locked(&mut state, "");
    drop(state);
    hal.sig.notify(&sessions);
    let windows = with_mirror(|m| {
        m.trees.keys().copied().filter(|key| sessions.contains(&((*key >> 32) as u32))).collect::<Vec<_>>()
    });
    hal.wait_until(timeout, |_| {
        with_mirror(|m| windows.iter().all(|key| m.tree(*key).is_none_or(|t| t.lookup_seq >= seq)))
    });
}

/// A request's hold, released on success and on every early return.
pub(crate) struct SnapshotHold<'a> {
    hal: &'a Hal,
    bit: u32,
}
impl<'a> SnapshotHold<'a> {
    pub(crate) fn new(hal: &'a Hal, bit: u32, timeout: Duration) -> Self {
        let seq = hold_in(hal, bit);
        let hold = Self { hal, bit };
        wait_current(hal, seq, timeout);
        hold
    }
}
impl Drop for SnapshotHold<'_> {
    fn drop(&mut self) {
        release_in(self.hal, self.bit);
    }
}

/// A process-wide lookup sequence for the HAL remote. Zero is reserved for no lookup.
fn next_lookup_seq() -> u32 {
    #[relax_api::relax_api]
    static NEXT: AtomicU32 = AtomicU32::new(1);
    loop {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        if seq != 0 { return seq; }
    }
}

/// Requests a lookup from all sessions, including ones still drawing their first tree,
/// allocating its sequence in queue order.
pub(crate) fn request_lookup(query: &str) -> u32 {
    request_lookup_in(Hal::global(), query)
}

pub(crate) fn request_lookup_in(hal: &Hal, query: &str) -> u32 {
    let mut state = lock(&hal.state);
    let (seq, sessions) = request_lookup_locked(&mut state, query);
    drop(state);
    hal.sig.notify(&sessions);
    seq
}

fn request_lookup_locked(state: &mut crate::State, query: &str) -> (u32, Vec<u32>) {
    let seq = next_lookup_seq();
    let sessions = state.world.session_ids();
    for sid in &sessions {
        state.world.to_session(*sid, |q| q.a11y_lookup(seq, query.as_bytes()));
    }
    (seq, sessions)
}

#[derive(Default)]
struct Completions {
    requests: HashMap<u64, (u32, Option<u8>)>,
}
fn completions() -> &'static (Mutex<Completions>, Condvar) {
    static DONE: OnceLock<(Mutex<Completions>, Condvar)> = OnceLock::new();
    DONE.get_or_init(|| (Mutex::new(Completions::default()), Condvar::new()))
}

/// Enqueue for the owning session. A zero request id is replaced with a process-unique id.
pub(crate) fn inject_action(window: u64, action: ActionRequest, flags: u32) -> u64 {
    inject_action_in(Hal::global(), window, action, flags)
}

pub(crate) fn inject_action_in(hal: &Hal, window: u64, mut action: ActionRequest, flags: u32) -> u64 {
    #[relax_api::relax_api]
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let sid = (window >> 32) as u32;
    let (done, _) = completions();
    {
        let mut done = lock(done);
        if action.req == 0 || done.requests.contains_key(&action.req) {
            loop {
                action.req = NEXT.fetch_add(1, Ordering::Relaxed);
                if action.req != 0 && !done.requests.contains_key(&action.req) {
                    break;
                }
            }
        }
        done.requests.insert(action.req, (sid, None));
    }
    let mut bytes = Vec::new();
    makepad_a11y::wire::encode_action(&action, &mut bytes);
    let mut state = lock(&hal.state);
    let id = state.world.session(sid).and_then(|s| {
        s.windows
            .keys_of(sid)
            .into_iter()
            .find(|id| id.index == window as u32)
    });
    if let Some(id) = id {
        state.world.to_session(sid, |q| q.a11y_action(id, &bytes, flags));
    } else {
        action_done(sid, action.req, ActionResult::NoSuchNode as u8);
    }
    drop(state);
    hal.sig.notify(&[sid]);
    action.req
}

/// Release a fire-and-forget caller's completion slot. The queued action still runs.
#[relax_api::relax_api(loader = "the HAL's accessibility backends release an action they answered: JIT code has no use for it")]
pub fn forget_action(req: u64) {
    lock(&completions().0).requests.remove(&req);
}

pub(crate) fn action_done(session: u32, req: u64, result: u8) {
    let (done, cv) = completions();
    if let Some((owner, value)) = lock(done).requests.get_mut(&req) {
        if *owner == session {
            *value = Some(ActionResult::from_u8(result) as u8);
        }
    }
    cv.notify_all();
}

pub(crate) fn close_session(session: u32) {
    drop_session(session);
    let (done, cv) = completions();
    lock(done)
        .requests
        .retain(|_, (owner, _)| *owner != session);
    cv.notify_all();
}

/// Remote/automation threads only. Timeout leaves the result available for a later wait.
#[relax_api::relax_api(loader = "the HAL's accessibility backends wait for an action's answer: JIT code has no use for it")]
pub fn wait_done(req: u64, timeout: Duration) -> Option<u8> {
    let (done, cv) = completions();
    let deadline = Instant::now() + timeout;
    let mut done = lock(done);
    loop {
        let (_, result) = *done.requests.get(&req)?;
        if let Some(result) = result {
            done.requests.remove(&req);
            return Some(result);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        done = cv
            .wait_timeout(done, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct Native;
#[cfg(not(target_arch = "wasm32"))]
impl remote::Backend for Native {
    fn activate(&self, timeout: Duration) {
        let seq = hold_in(Hal::global(), consumer::REMOTE);
        wait_current(Hal::global(), seq, timeout);
    }
    fn deactivate(&self) {
        release_in(Hal::global(), consumer::REMOTE);
    }
    fn trees(&self) -> remote::Trees {
        let mut trees = with_mirror(|m| m.trees.iter().map(|(k,t)| (*k,t.clone())).collect::<Vec<_>>());
        trees.sort_by_key(|(k,_)| *k);
        trees
    }
    fn wait_change(&self, versions: &[(u64,u64)], timeout: Duration) {
        Hal::global().wait_until(timeout, |_| {
            with_mirror(|m| m.trees.len() != versions.len() || versions.iter().any(|(k,v)| m.tree(*k).is_none_or(|t| t.updates != *v)))
        });
    }
    fn lookup(&self, query: &str) -> u32 {
        request_lookup(query)
    }
    fn wait_lookup(&self, seq: u32, timeout: Duration) {
        let windows = with_mirror(|m| m.trees.keys().copied().collect::<Vec<_>>());
        Hal::global().wait_until(timeout, |_| {
            with_mirror(|m| windows.iter().all(|key| m.tree(*key).is_none_or(|t| t.lookup_seq >= seq)))
        });
    }
    fn action(&self, window: u64, request: ActionRequest, flags: u32, timeout: Duration) -> Result<ActionResult,String> {
        let req = inject_action(window, request, flags);
        wait_done(req, timeout).map(ActionResult::from_u8).ok_or_else(|| format!("action {req} timed out; inspect before retrying"))
    }
    fn wait_action(&self, req: u64, timeout: Duration) -> Result<Option<ActionResult>,String> {
        if !lock(&completions().0).requests.contains_key(&req) { return Err(format!("action {req}: no such pending action")); }
        Ok(wait_done(req, timeout).map(ActionResult::from_u8))
    }
    fn present(&self, window: u64, timeout: Duration) -> Result<(), String> {
        let query = format!("a11y_present {}", window as u32);
        let reply = Hal::global().query((window >> 32) as u32, query.as_bytes(), timeout).ok_or("presentation timed out; action may already be applied")?;
        if reply == b"ok" { Ok(()) } else { Err(String::from_utf8_lossy(&reply).into_owned()) }
    }
    fn type_text(&self, window: u64, text: &str) -> Result<(), String> {
        let hal = Hal::global();
        let session = (window >> 32) as u32;
        {
            let mut state = lock(&hal.state);
            let s = state.world.session_mut(session).ok_or("window closed")?;
            let id = s.windows.keys_of(session).into_iter().find(|id| id.index == window as u32).ok_or("window closed")?;
            s.events.text(id, crate::input::text::TYPED, text.as_bytes(), crate::input::MOD_INJECTED);
        }
        hal.sig.notify(&[session]);
        Ok(())
    }

    fn refusals(&self, window: u64) -> (u64, String) {
        lock(refusals_by_window()).get(&window).cloned().unwrap_or_default()
    }

    fn os_selfcheck(&self, window: u64, act: bool) -> Result<String, String> {
        let check = os_selfcheck().get().ok_or("this backend has no OS accessibility adapter")?;
        Ok(check(window, act))
    }

    fn user_seq(&self, _window: u64) -> Result<u64, String> {
        Ok(user_seq())
    }

    fn pointer(&self, window: u64, event: remote::PointerEvent, x: f64, y: f64, button: u32, mods: u32) -> Result<(), String> {
        let (hal, session) = (Hal::global(), (window >> 32) as u32);
        let id = hal.with_world(|w| w.session(session).and_then(|s| s.windows.keys_of(session).into_iter().find(|id| id.index == window as u32))).ok_or("window closed")?;
        hal.inject(session, match event {
            remote::PointerEvent::Move => crate::RawEvent::mouse_move(id, x, y, 0.0, 0.0, mods),
            remote::PointerEvent::Down => crate::RawEvent::mouse_down(id, x, y, button, mods),
            remote::PointerEvent::Up => crate::RawEvent::mouse_up(id, x, y, button, mods),
        });
        Ok(())
    }

    fn frames(&self, window: u64) -> u64 {
        Hal::global().with_world(|w| w.session((window >> 32) as u32).map_or(0, |s| s.stats.window_frames))
    }
}

/// Reply bytes written back across the C boundary: `ctx` is the caller's reply, the bytes are
/// whole lines the callee's `Out` formed and bounded.
#[cfg(not(target_arch = "wasm32"))]
pub type UiWrite = extern "C" fn(ctx: *mut u8, bytes: *const u8, len: usize);

/// Optional host routing, called on the consumer worker before the local mirrors: the request
/// in its wire form (`Req::to_wire`) and where the reply's lines go; returns whether it answered.
/// A C entry, so a router that `makepad run` JIT-compiles (the WM's) is called by the HAL's own
/// code: make one with [`serve_ui_route`]. The callback must release its own registry locks
/// before waiting or dispatching.
#[cfg(not(target_arch = "wasm32"))]
pub type UiRouter = extern "C" fn(req: *const u8, len: usize, ctx: *mut u8, write: UiWrite) -> bool;

#[cfg(not(target_arch = "wasm32"))]
static UI_ROUTERS: Mutex<Vec<UiRouter>> = Mutex::new(Vec::new());

/// Adds a host router (once per entry). An op: the routers live with the HAL's code.
#[cfg(not(target_arch = "wasm32"))]
#[relax_api::relax_api]
pub fn register_ui_router(router: UiRouter) {
    let mut routers = lock(&UI_ROUTERS);
    if !routers.iter().any(|existing| *existing as usize == router as usize) {
        routers.push(router);
    }
}

/// Writes to the reply `ctx` points at (an `Out` of the side that made this entry).
#[cfg(not(target_arch = "wasm32"))]
extern "C" fn relay_to_out(ctx: *mut u8, bytes: *const u8, len: usize) {
    let out = unsafe { &mut *(ctx as *mut makepad_remote_core::Out) };
    out.relay(unsafe { std::slice::from_raw_parts(bytes, len) });
}

/// Lines written to a reply across the C boundary.
#[cfg(not(target_arch = "wasm32"))]
struct UiWriter {
    ctx: *mut u8,
    write: UiWrite,
}
#[cfg(not(target_arch = "wasm32"))]
impl std::io::Write for UiWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        (self.write)(self.ctx, b.as_ptr(), b.len());
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs `route` (a router of the caller's side) on a request that came across the C boundary, the
/// body of a [`UiRouter`] entry:
/// `extern "C" fn r(q: *const u8, n: usize, c: *mut u8, w: UiWrite) -> bool { unsafe { serve_ui_route(dispatch, q, n, c, w) } }`.
///
/// # Safety
/// The arguments are what the HAL passes a [`UiRouter`].
#[cfg(not(target_arch = "wasm32"))]
pub unsafe fn serve_ui_route(route: fn(&makepad_remote_core::Req, &mut makepad_remote_core::Out) -> bool, req: *const u8, len: usize, ctx: *mut u8, write: UiWrite) -> bool {
    let Some(req) = makepad_remote_core::Req::from_wire(unsafe { std::slice::from_raw_parts(req, len) }) else { return false };
    let mut w = UiWriter { ctx, write };
    let mut out = makepad_remote_core::Out::new(&mut w);
    route(&req, &mut out)
}

/// `ui` requests: the host routers, then the local mirrors (`local`: the local mirrors only). An
/// op: routers, mirrors and snapshots live with the HAL's code; the request crosses in its wire
/// form and the reply comes back through `write`.
#[cfg(not(target_arch = "wasm32"))]
#[relax_api::relax_api]
pub fn dispatch_ui(local: bool, req: *const u8, len: usize, ctx: *mut u8, write: UiWrite) -> bool {
    let Some(req) = makepad_remote_core::Req::from_wire(unsafe { std::slice::from_raw_parts(req, len) }) else { return false };
    let mut w = UiWriter { ctx, write };
    let mut out = makepad_remote_core::Out::new(&mut w);
    // Validate before a host router can fan out or forward the request.
    if req.cmd == "ui" {
        if let Some(params) = makepad_remote_core::params::ui(req.pos.first().map_or("", String::as_str)) {
            if let Err(e) = req.validate_params(params) { out.err(&e); return true; }
        }
    }
    if local { dispatch_mirrors(&req, &mut out) } else { dispatch_routed(&req, &mut out) }
}

#[cfg(not(target_arch = "wasm32"))]
fn dispatch_routed(req: &makepad_remote_core::Req, out: &mut makepad_remote_core::Out) -> bool {
    let routers = lock(&UI_ROUTERS).clone();
    if !routers.is_empty() {
        let wire = req.to_wire();
        for route in routers {
            let mut answered = false;
            let reply = out as *mut makepad_remote_core::Out as *mut u8;
            if !relax_api::app_call(|| answered = route(wire.as_ptr(), wire.len(), reply, relay_to_out)) {
                // its code's run has ended
                lock(&UI_ROUTERS).retain(|existing| *existing as usize != route as usize);
                continue;
            }
            if answered {
                return true;
            }
        }
    }
    if req.get("app").is_some() || req.get("machine").is_some() {
        out.err("this endpoint has no matching semantic host route");
        return true;
    }
    dispatch_mirrors(req, out)
}

/// Calls [`dispatch_ui`] for a request and reply of this side.
#[cfg(not(target_arch = "wasm32"))]
fn dispatch_across(local: bool, req: &makepad_remote_core::Req, out: &mut makepad_remote_core::Out) -> bool {
    let wire = req.to_wire();
    dispatch_ui(local, wire.as_ptr(), wire.len(), out as *mut makepad_remote_core::Out as *mut u8, relay_to_out)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn dispatch(req: &makepad_remote_core::Req, out: &mut makepad_remote_core::Out) -> bool {
    if req.cmd != "ui" { return false; }
    dispatch_across(false, req, out)
}

/// Local HAL sessions only; hosts use this to include their own shell without routing again.
#[cfg(not(target_arch = "wasm32"))]
pub fn dispatch_local(req: &makepad_remote_core::Req, out: &mut makepad_remote_core::Out) -> bool {
    if req.cmd != "ui" { return false; }
    dispatch_across(true, req, out)
}

#[cfg(not(target_arch = "wasm32"))]
fn dispatch_mirrors(req: &makepad_remote_core::Req, out: &mut makepad_remote_core::Out) -> bool {
    if req.cmd != "ui" { return false; }
    remote::dispatch(req, out, &Native, SNAPSHOTS.get_or_init(Default::default));
    true
}

#[cfg(not(target_arch = "wasm32"))]
static SNAPSHOTS: OnceLock<remote::Snapshots> = OnceLock::new();

/// (`hal::end_run`) A router in ended code goes at its next call (`dispatch_across`), the
/// completions with the session.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn end_run() {
    if let Some(snapshots) = SNAPSHOTS.get() {
        snapshots.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backend_id, window_kind, CmdWriter, Id, OpenReq};
    use makepad_a11y::{Node, NodeId, Role, TreeUpdate};

    #[test]
    fn snapshot_holds_balance_without_sessions() {
        let hal = Hal::new();
        let bit = consumer::AUTOMATION;
        assert_eq!(hold_in(&hal, bit), 0, "no sessions need a snapshot acknowledgement");
        assert_eq!(hold_in(&hal, bit), 0, "an overlapping hold also has nothing to wait for");
        assert_ne!(consumers() & bit, 0, "two holds enable the consumer");
        release_in(&hal, bit);
        assert_ne!(consumers() & bit, 0, "one remaining hold keeps the consumer enabled");
        release_in(&hal, bit);
        assert_eq!(consumers() & bit, 0, "the last release disables the consumer");
        release_in(&hal, bit);
        assert_eq!(consumers() & bit, 0, "an unmatched release cannot underflow the count");
    }

    /// A snapshot read over a builder another consumer keeps on (the OS adapter while the
    /// desktop's accessibility bus is on, as on a Linux node) asks the app whether its tree is
    /// still current and reads the answer, never the last frame's tree as it stood: a client
    /// that heard the app set its title (a worker's answer) reads that title.
    #[test]
    fn a_snapshot_over_a_builder_already_on_reads_the_tree_the_app_acknowledges() {
        use crate::{EventStore, HalEvent};
        let hal = Hal::new();
        let sid = hal.open(&OpenReq { backend: backend_id::HEADLESS, ..Default::default() }).session;
        let window = Id::new(0, 1);
        let titled = |name: &str| {
            let update = TreeUpdate {
                full: true,
                root: NodeId(1),
                nodes: vec![Node { id: NodeId(1), role: Role::Window, name: name.to_string(), ..Default::default() }],
                ..Default::default()
            };
            let mut bytes = Vec::new();
            makepad_a11y::wire::encode_update(&update, &mut bytes);
            bytes
        };
        let mut writer = CmdWriter::new(sid);
        writer.window_create(window, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 100.0, 100.0], false);
        writer.a11y_update(window, &titled("Fab"));
        hal.submit(&writer.buf());
        request_consumer_in(&hal, consumer::HOST, true);
        let key = window_key(sid, window.index);
        let (asked, read) = std::thread::scope(|s| {
            let reader = s.spawn(|| {
                let _hold = SnapshotHold::new(&hal, consumer::REMOTE, Duration::from_secs(2));
                with_tree(key, |t| t.nodes[&NodeId(1)].name.clone())
            });
            // The app: hears the lookup, draws the title its worker set and acknowledges.
            let mut store = EventStore::new(sid, 64, 4096);
            let asked = loop {
                let mut buf = store.buf();
                let count = hal.pump(0, &mut buf);
                let seq = store.reader(count, buf.arena_len).find_map(|(_, event)| match event {
                    HalEvent::A11yLookup { seq, query } if query.is_empty() => Some(seq),
                    _ => None,
                });
                if seq.is_some() || reader.is_finished() {
                    break seq;
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            if let Some(seq) = asked {
                writer.clear();
                writer.a11y_update(window, &titled("Untitled · Fab"));
                writer.a11y_lookup_done(seq);
                hal.submit(&writer.buf());
            }
            (asked, reader.join().unwrap())
        });
        request_consumer_in(&hal, consumer::HOST, false);
        assert!(hal.close(sid));
        assert!(asked.is_some(), "the read asks the app for a snapshot acknowledgement");
        assert_eq!(read.as_deref(), Some("Untitled · Fab"), "the read sees the tree the app acknowledged, not the last frame's");
    }

    #[test]
    fn commands_apply_to_owning_window_and_teardown_drops_mirrors() {
        let hal = Hal::new();
        let a = hal
            .open(&OpenReq {
                backend: backend_id::HEADLESS,
                ..Default::default()
            })
            .session;
        let b = hal
            .open(&OpenReq {
                backend: backend_id::HEADLESS,
                ..Default::default()
            })
            .session;
        let window = Id::new(0, 1);
        let mut bytes = Vec::new();
        for sid in [a, b] {
            let mut writer = CmdWriter::new(sid);
            writer.window_create(
                window,
                window_kind::NORMAL,
                Id::NONE,
                [0.0, 0.0, 100.0, 100.0],
                false,
            );
            let update = TreeUpdate {
                full: true,
                root: NodeId(1),
                nodes: vec![Node {
                    id: NodeId(1),
                    role: Role::Window,
                    name: sid.to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            makepad_a11y::wire::encode_update(&update, &mut bytes);
            writer.a11y_update(window, &bytes);
            hal.submit(&writer.buf());
        }
        for sid in [a, b] {
            assert_eq!(
                with_tree(window_key(sid, 0), |t| t.node(NodeId(1)).unwrap().name.clone()).unwrap(),
                sid.to_string()
            );
        }
        let mut writer = CmdWriter::new(a);
        writer.window_close(window);
        hal.submit(&writer.buf());
        let has_trees = |sid: u32| with_mirror(|m| m.trees.keys().any(|k| (k >> 32) as u32 == sid));
        assert!(!has_trees(a));
        assert!(has_trees(b));
        assert!(hal.close(b));
        assert!(lock(&hal.state).world.session(b).is_none());
        assert!(!has_trees(b));
        hal.close(a);
    }

    #[test]
    fn bridge_actions_round_trip_with_their_origin_and_completion() {
        use crate::{EventStore, HalEvent};
        use makepad_a11y::Actions;
        let hal = Hal::global();
        let sid = hal
            .open(&OpenReq {
                backend: backend_id::HEADLESS,
                ..Default::default()
            })
            .session;
        let window = Id::new(0, 1);
        let other = Id::new(1, 1);
        let mut writer = CmdWriter::new(sid);
        for id in [window, other] {
            writer.window_create(id, window_kind::NORMAL, Id::NONE, [0., 0., 100., 100.], false);
        }
        hal.submit(&writer.buf());
        let mut store = EventStore::new(sid, 64, 4096);
        let mut deliver = |id: Id, node, action| {
            let req = inject_os_action(window_key(sid, id.index), ActionRequest {
                req: 0, node, action, arg: Default::default(),
            });
            assert_ne!(req, 0);
            let mut buf = store.buf();
            let count = hal.pump(0, &mut buf);
            let flags = store.reader(count, buf.arena_len).find_map(|(_, event)| {
                let HalEvent::A11yAction { window, bytes, flags } = event else { return None };
                let received = makepad_a11y::wire::decode_action(bytes).unwrap();
                assert_eq!((window, received.req, received.node, received.action), (id, req, node, action));
                Some(flags)
            }).expect("bridge action was queued");
            writer.clear();
            writer.a11y_action_done(req, ActionResult::Handled as u32);
            hal.submit(&writer.buf());
            assert_eq!(wait_done(req, Duration::ZERO), Some(ActionResult::Handled as u8));
            flags
        };
        let key = window_key(sid, window.index);
        let node = NodeId(123);
        let action = Actions::TOGGLE;
        let injected = crate::input::MOD_INJECTED;
        announce_self_check(key, node, action);
        assert_eq!(deliver(other, node, action), 0, "different window");
        assert_eq!(deliver(window, NodeId(124), action), 0, "different node");
        assert_eq!(deliver(window, node, Actions::PRESS), 0, "different action");
        assert_eq!(deliver(window, node, action), injected, "matching self-check");
        assert_eq!(deliver(window, node, action), 0, "native press after consumption");

        std::thread::spawn(move || {
            announce_self_check(key, node, action);
            let (_reply, wait) = std::sync::mpsc::channel::<()>();
            assert_eq!(wait.recv_timeout(Duration::ZERO), Err(std::sync::mpsc::RecvTimeoutError::Timeout));
        }).join().unwrap();
        assert_eq!(deliver(window, node, action), injected, "late delivery after the check's wait ended");

        announce_self_check(key, node, action);
        announce_self_check(key, node, action);
        assert_eq!(deliver(window, node, action), injected);
        assert_eq!(deliver(window, node, action), injected, "second identical announcement");
        assert_eq!(deliver(window, node, action), 0, "both announcements consumed");
        let missing = inject_action(window_key(sid, 99), ActionRequest {
            req: 0, node: NodeId(123), action: Actions::TOGGLE, arg: Default::default()
        }, injected);
        assert_eq!(
            wait_done(missing, Duration::ZERO),
            Some(ActionResult::NoSuchNode as u8)
        );
        assert!(hal.close(sid));
    }

    #[test]
    fn completion_survives_timeout_until_wait_or_session_end() {
        let sid = u32::MAX;
        let req = u64::MAX;
        lock(&completions().0).requests.insert(req, (sid, None));
        assert_eq!(wait_done(req, Duration::ZERO), None);
        action_done(sid - 1, req, ActionResult::Handled as u8);
        assert_eq!(
            wait_done(req, Duration::ZERO),
            None,
            "another session cannot complete the request"
        );
        action_done(sid, req, ActionResult::Fallback as u8);
        assert_eq!(
            wait_done(req, Duration::ZERO),
            Some(ActionResult::Fallback as u8)
        );
        assert_eq!(wait_done(req, Duration::ZERO), None);
        lock(&completions().0).requests.insert(req, (sid, Some(0)));
        close_session(sid);
        assert_eq!(wait_done(req, Duration::ZERO), None);
    }
}
