#![forbid(unsafe_code)]
//! The lifecycle of same-document view transitions (CSS View Transitions 1 §6-7, 2 §2):
//! `startViewTransition()` of a document or an element, and `ViewTransition`.
//!
//! A transition has a scope: an element, or the document, which its document element stands for
//! too. Scopes run side by side, each with one active transition, through these steps:
//!
//! - The next rendering update captures the old state ([`WebHost::vt_capture_old`]). From then on
//!   the scope shows its old painting. The page itself shows no new frames at all and runs no
//!   animation frame callbacks.
//! - The next task calls the update callbacks, in the order the transitions were made. When the
//!   promise of one fulfils, `updateCallbackDone` resolves, the new state is captured, the
//!   animations of the pseudo-element tree start and `ready` resolves.
//! - Every later rendering update, after its animation frame callbacks, checks whether an
//!   animation or a `waitUntil()` promise keeps the transition going. Once none does, the next
//!   one begins with the scope painting itself again and `finished` resolving.
//!
//! Skipping takes the tree away at once and rejects `ready`; a callback not called yet is still
//! called, and `finished` follows `updateCallbackDone`. In a document that is not laid out a
//! transition goes through the same steps without capturing or drawing anything.
//!
//! `transition.types` (`ViewTransitionTypeSet`) and the `PageSwapEvent` / `PageRevealEvent`
//! constructors are script ([`PRELUDE`]), compiled when a page first touches one.
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, internal, method, own, prop, host_parts, with_host, HostClass, WebHost};
use crate::locks_js::{bound, dom_error, native, when_settled};
use crate::messaging_js::{define_interface, dyn_id, illegal};
use crate::session::{Events, PageSession};
use crate::view_transitions_css::{type_state, ACTIVE_STATE};
use crate::view_transitions_capture::Capture;
use crate::view_transitions_paint::{Drawing, Seen};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsException, JsValue, ObjId};
use makepad_web_dom::NodeId;
use makepad_web_types::TextMeasurer;
use std::collections::BTreeMap;
use std::time::Duration;

/// How long an update callback may take before its transition is skipped.
const UPDATE_TIMEOUT_MS: f64 = 4000.;
const HIDDEN: &str = "Transition was aborted because the document is hidden";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Waits for the rendering update that captures the old state.
    Pending,
    /// The old state is captured: the update callback is due.
    Captured,
    /// The promise of the update callback is pending.
    Updating,
    Animating,
    /// Nothing keeps it going: the next rendering update ends it.
    Over,
    Skipped,
}

struct Transition {
    obj: ObjId,
    callback: Option<ObjId>,
    /// `updateCallbackDone`, `ready`, `finished`.
    caps: [Capability; 3],
    phase: Phase,
    /// Whether the update callback was called, and how its promise settled.
    called: bool,
    updated: Option<bool>,
    /// The `waitUntil()` promises that are pending.
    waiting: u32,
    /// The host time at which a pending update callback is too late.
    deadline: f64,
    types: Vec<String>,
    /// What it was started on: the document, or an element of it.
    scope: NodeId,
    document: NodeId,
}

impl Transition {
    /// Whether its update callback is the next task's.
    fn callback_due(&self) -> bool { !self.called && matches!(self.phase, Phase::Captured | Phase::Skipped) }
}

/// The host object's internal slots after the three promises: the initial types, an array
/// that `types` replaces by its `ViewTransitionTypeSet` on the first read, then the root element.
const TYPES: usize = 3;
const TYPE_SET: usize = 4;
const ROOT: usize = 5;
/// The realm's cached prelude hooks.
const HOOKS: &str = "ViewTransitionHooks";

/// The lane's state: one field of `PlatformSubsystems`.
#[derive(Default)]
pub(crate) struct VtState {
    class: Option<HostClassId>,
    /// The native functions behind `settled`, `waited` and `types_changed`.
    fns: Option<[ObjId; 3]>,
    live: BTreeMap<u64, Transition>,
    /// The active transition of each scope that has one.
    pub(crate) active: BTreeMap<NodeId, u64>,
    /// What the transitions captured, by scope.
    pub(crate) drawings: BTreeMap<NodeId, Box<Drawing>>,
    /// The documents that show a transition, as last painted, and whether they are to be cut
    /// anew whatever repainted.
    pub(crate) lives: BTreeMap<NodeId, Capture>,
    pub(crate) stale: bool,
    pub(crate) seen: Seen,
}

impl VtState {
    pub(crate) fn owns_class(&self, c: HostClassId) -> bool { self.class == Some(c) }
    pub(crate) fn trace_object(&mut self, _: HostClassId, _: u64, _: &mut GcTracer<'_>) {}
    pub(crate) fn finalize_object(&mut self, _: HostClassId, _: u64) {}

    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        for o in self.fns.into_iter().flatten() { tr.mark_obj(o); }
        for t in self.live.values() {
            tr.mark_obj(t.obj);
            if let Some(cb) = t.callback { tr.mark_obj(cb); }
            for c in t.caps { c.trace(tr); }
        }
    }

    /// Whether a transition waits for a turn or a frame. One that only paused animations hold
    /// does not.
    pub(crate) fn has_pending_work(&self) -> bool {
        self.live.values().any(|t| match t.phase {
            Phase::Updating => false,
            Phase::Skipped => !t.called,
            Phase::Animating => match self.drawings.get(&t.scope) {
                Some(d) => d.view.anim.has_active() || t.waiting == 0 && !d.view.has_active_animations(),
                None => t.waiting == 0,
            },
            Phase::Pending | Phase::Captured | Phase::Over => true,
        })
    }

    /// When the next turn is due at host time `now`: at once for an update callback, at the
    /// deadline of a pending one.
    pub(crate) fn next_wakeup(&self, now: f64) -> Option<Duration> {
        self.live.values().filter_map(|t| match t.phase {
            _ if t.callback_due() => Some(Duration::ZERO),
            // Rounded up: a clock moved on by it has reached the deadline.
            Phase::Updating => Some(Duration::from_nanos(((t.deadline - now).max(0.) * 1e6).ceil() as u64)),
            _ => None,
        }).min()
    }

    /// Whether the frame on screen stays until the new state of the page is captured (rendering
    /// suppression).
    pub(crate) fn holds_frames(&self) -> bool { !self.drawings.is_empty() && self.drawings.values().any(|d| d.holds_page()) }

    pub(crate) fn shutdown(&mut self) {
        self.live.clear();
        self.active.clear();
        self.drawings.clear();
        self.lives.clear();
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() { return; }
    let Some(doc) = h.try_bootstrap_root_proto("Document") else { return };
    let st = &mut h.sub.view_transitions;
    st.class = Some(vm.register_host_class("ViewTransition"));
    st.fns = Some([native(vm, "", 3, settled), native(vm, "", 1, waited), native(vm, "", 2, types_changed)]);
    let vt = define_interface(vm, h, "ViewTransition", "", illegal);
    accessor(vm, vt, "updateCallbackDone", Some(|cx, t, _| slot(cx, t, 0)), None);
    accessor(vm, vt, "ready", Some(|cx, t, _| slot(cx, t, 1)), None);
    accessor(vm, vt, "finished", Some(|cx, t, _| slot(cx, t, 2)), None);
    method(vm, vt, "skipTransition", 0, |cx, t, _| {
        let id = this_id(cx, t)?;
        let reason = dom_error(cx, "AbortError", "Transition was skipped");
        skip(cx, id, reason)?;
        Ok(JsValue::UNDEFINED)
    });
    accessor(vm, vt, "types", Some(types), None);
    accessor(vm, vt, "transitionRoot", Some(transition_root), None);
    method(vm, vt, "waitUntil", 1, wait_until);
    for proto in [Some(doc), h.try_bootstrap_root_proto("Element")].into_iter().flatten() {
        method(vm, proto, "startViewTransition", 0, start);
        accessor(vm, proto, "activeViewTransition", Some(active), None);
    }
    let global = vm.global;
    accessor(vm, global, "ViewTransitionTypeSet", Some(|cx, _, _| lazy_global(cx, "ViewTransitionTypeSet")), None);
    accessor(vm, global, "PageSwapEvent", Some(|cx, _, _| lazy_global(cx, "PageSwapEvent")), None);
    accessor(vm, global, "PageRevealEvent", Some(|cx, _, _| lazy_global(cx, "PageRevealEvent")), None);
}

/// The prelude's hooks, running it the first time: it defines the script interfaces over
/// their lazy accessors.
fn hooks(cx: &mut JsContext) -> JsResult<ObjId> {
    let (doc, cached) = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        Ok((doc, h.frames.frame_protos.get(&(doc, HOOKS)).copied()))
    })?;
    if let Some(cached) = cached { return Ok(cached); }
    let install = crate::cache_js::compile_function(cx, PRELUDE, "view-transitions")?;
    let made = cx.call(JsValue::from_obj(install), JsValue::UNDEFINED, &[])?;
    let made = made.as_obj().ok_or_else(|| cx.vm.type_error("View transitions are unavailable"))?;
    with_host(cx, |_, h| { h.frames.frame_protos.insert((doc, HOOKS), made); Ok(()) })?;
    Ok(made)
}

fn lazy_global(cx: &mut JsContext, name: &str) -> JsResult<JsValue> {
    hooks(cx)?;
    let global = cx.vm.global;
    Ok(own(cx.vm, global, name))
}

/// Native function `i` of `VtState::fns` with a transition as its first argument.
fn hook(cx: &mut JsContext, i: usize, id: u64, args: &[JsValue]) -> JsResult<JsValue> {
    let f = with_host(cx, |vm, h| h.sub.view_transitions.fns.map(|f| f[i]).ok_or_else(|| vm.type_error("View transitions are unavailable")))?;
    let f = bound(cx.vm, f, std::iter::once(JsValue::number(id as f64)).chain(args.iter().copied()).collect());
    Ok(cx.root(f))
}

/// `transition.types`: the same set on every read.
fn types(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = this_id(cx, t)?;
    let set = internal(cx.vm, t, TYPE_SET);
    if !set.is_nullish() { return Ok(set); }
    let hooks = hooks(cx)?;
    let make = own(cx.vm, hooks, "typeSet");
    let initial = internal(cx.vm, t, TYPES);
    let changed = hook(cx, 2, id, &[])?;
    let set = cx.call(make, JsValue::UNDEFINED, &[initial, changed])?;
    if let Some(slot) = t.as_obj().and_then(|o| cx.vm.host_internal_mut(o)).and_then(|s| s.get_mut(TYPE_SET)) { *slot = set; }
    Ok(set)
}

/// The set of `types` changed to `(id, values)`.
fn types_changed(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = arg(a, 0).as_number().unwrap_or(0.) as u64;
    let mut types = Vec::new();
    crate::web_apis::for_each_iterable(cx, arg(a, 1), |cx, v| { types.push(cx.to_string(v)?.to_string()); Ok(()) })?;
    let (_, h) = host_parts(cx)?;
    let Some(t) = h.sub.view_transitions.live.get_mut(&id) else { return Ok(JsValue::UNDEFINED) };
    t.types = types;
    let scope = t.scope;
    h.vt_publish_states(scope);
    Ok(JsValue::UNDEFINED)
}

/// `transition.transitionRoot`: the originating element of its pseudo-elements.
fn transition_root(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    this_id(cx, t)?;
    Ok(internal(cx.vm, t, ROOT))
}

/// `transition.waitUntil(promise)`: the transition does not finish before the promise settles.
fn wait_until(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = this_id(cx, t)?;
    crate::dom_bindings::require_args(cx, a, 1)?;
    let waits = with_host(cx, |_, h| Ok(h.sub.view_transitions.live.get_mut(&id).map(|t| t.waiting += 1).is_some()))?;
    if waits {
        let done = hook(cx, 1, id, &[])?;
        when_settled(cx, arg(a, 0), done, done)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn waited(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = arg(a, 0).as_number().unwrap_or(0.) as u64;
    let (_, h) = host_parts(cx)?;
    if let Some(t) = h.sub.view_transitions.live.get_mut(&id) { t.waiting = t.waiting.saturating_sub(1); }
    Ok(JsValue::UNDEFINED)
}

/// `document.activeViewTransition`, and that of an element.
fn active(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let node = h.node(vm, t, HostClass::Node)?;
    let scope = h.vt_scope(node);
    let st = &h.sub.view_transitions;
    let found = st.active.get(&scope).and_then(|id| st.live.get(id));
    Ok(found.map_or(JsValue::NULL, |t| JsValue::from_obj(t.obj)))
}

fn this_id(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    let (vm, h) = host_parts(cx)?;
    let class = h.sub.view_transitions.class.unwrap_or(crate::js_host::NO_CLASS);
    dyn_id(vm, t, class).ok_or_else(|| vm.type_error("Illegal invocation"))
}

/// A promise attribute: a wrong `this` rejects rather than throws (WebIDL).
fn slot(cx: &mut JsContext, t: JsValue, i: usize) -> JsResult<JsValue> {
    match this_id(cx, t) {
        Ok(_) => Ok(internal(cx.vm, t, i)),
        Err(error @ JsException::Thrown(_)) => {
            let cap = Capability::new(cx)?;
            cap.settle(cx, Err(error))
        }
        Err(e) => Err(e),
    }
}

/// `startViewTransition(callback)` or `({ update, types })` of a document or an element.
fn start(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (scope, document) = with_host(cx, |vm, h| {
        let node = h.node(vm, t, HostClass::Node)?;
        Ok((h.vt_scope(node), h.owner_document(node)))
    })?;
    let opt = arg(a, 0);
    let mut types = Vec::new();
    let callback = if cx.vm.is_callable(opt) {
        opt
    } else if opt.is_object() {
        let types_value = prop(cx, opt, "types")?;
        if !types_value.is_nullish() {
            cx.root(types_value);
            crate::web_apis::for_each_iterable(cx, types_value, |cx, v| { types.push(cx.to_string(v)?.to_string()); Ok(()) })?;
        }
        prop(cx, opt, "update")?
    } else if opt.is_nullish() {
        JsValue::UNDEFINED
    } else {
        return Err(cx.vm.type_error("startViewTransition: the argument is not a function or options"));
    };
    if !callback.is_nullish() && !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("startViewTransition: 'update' is not a function")); }
    cx.root(callback);
    let caps = [Capability::new(cx)?, Capability::new(cx)?, Capability::new(cx)?];
    let (id, obj, previous, stop) = with_host(cx, |vm, h| {
        let id = h.fresh_id();
        let class = h.sub.view_transitions.class.unwrap_or(crate::js_host::NO_CLASS);
        let mut slots: Vec<JsValue> = caps.iter().map(|c| c.value()).collect();
        let initial = types.iter().map(|s| vm.new_string(s)).collect();
        slots.push(JsValue::from_obj(vm.new_array(initial)));
        slots.push(JsValue::NULL);
        slots.push(h.vt_origin(scope).map_or(JsValue::NULL, |n| h.wrap_node(vm, n)));
        let obj = vm.alloc_host_object(Some(h.proto(vm, "ViewTransition")), class, id, slots);
        let st = &mut h.sub.view_transitions;
        st.live.insert(id, Transition {
            obj, callback: callback.as_obj(), caps, phase: Phase::Pending, called: false, updated: None,
            waiting: 0, deadline: 0., types, scope, document,
        });
        let previous = st.active.get(&scope).copied();
        let stop = if scope != document && !h.page.dom.is_connected(document, scope) {
            Some(("InvalidStateError", "Transition was aborted because its element is not in a document"))
        } else if !h.is_in_active_doc(document) {
            Some(("AbortError", "Transition was skipped"))
        } else if !h.media_playback.yt.page_visible {
            Some(("InvalidStateError", HIDDEN))
        } else {
            None
        };
        Ok((id, obj, previous, stop))
    })?;
    cx.root(JsValue::from_obj(obj));
    if let Some((name, message)) = stop {
        let reason = dom_error(cx, name, message);
        skip(cx, id, reason)?;
        return Ok(JsValue::from_obj(obj));
    }
    if let Some(previous) = previous {
        let reason = dom_error(cx, "AbortError", "Transition was skipped");
        skip(cx, previous, reason)?;
    }
    with_host(cx, |_, h| {
        h.sub.view_transitions.active.insert(scope, id);
        h.vt_contain(scope, Some(None));
        h.vt_publish_states(scope);
        Ok(())
    })?;
    Ok(JsValue::from_obj(obj))
}

/// Ends the transition now, rejecting `ready` with `reason` unless it has settled.
fn skip(cx: &mut JsContext, id: u64, reason: JsException) -> JsResult<()> {
    let found = with_host(cx, |_, h| {
        let Some(t) = h.sub.view_transitions.live.get_mut(&id) else { return Ok(None) };
        let ready = match t.phase {
            Phase::Skipped => return Ok(None),
            Phase::Animating | Phase::Over => None,
            Phase::Pending | Phase::Captured | Phase::Updating => Some(t.caps[1]),
        };
        t.phase = Phase::Skipped;
        let finished = (t.updated == Some(true)).then_some(t.caps[2]);
        let obj = t.obj;
        h.vt_clear(id);
        if finished.is_some() { h.sub.view_transitions.live.remove(&id); }
        Ok(Some((obj, ready, finished)))
    })?;
    let Some((obj, ready, finished)) = found else { return Ok(()) };
    cx.root(JsValue::from_obj(obj));
    if let Some(cap) = finished { cap.root(cx); }
    if let Some(cap) = ready {
        if let JsException::Thrown(v) = &reason { cx.root(*v); }
        cap.settle(cx, Err(reason))?;
    }
    if let Some(cap) = finished { cap.settle(cx, Ok(JsValue::UNDEFINED))?; }
    Ok(())
}

/// The update callback's promise settled `(id, fulfilled, value)`.
fn settled(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = arg(a, 0).as_number().unwrap_or(0.) as u64;
    let (ok, value) = (cx.vm.truthy(arg(a, 1)), arg(a, 2));
    let found = with_host(cx, |_, h| {
        let Some(t) = h.sub.view_transitions.live.get_mut(&id) else { return Ok(None) };
        t.updated = Some(ok);
        Ok(Some((t.obj, t.caps, t.phase == Phase::Skipped)))
    })?;
    let Some((obj, caps, skipped)) = found else { return Ok(JsValue::UNDEFINED) };
    for v in [JsValue::from_obj(obj), value] { cx.root(v); }
    for cap in caps { cap.root(cx); }
    let result = |v: JsValue| if ok { Ok(JsValue::UNDEFINED) } else { Err(JsException::Thrown(v)) };
    caps[0].settle(cx, result(value))?;
    if !ok && !skipped { skip(cx, id, JsException::Thrown(value))?; }
    if skipped || !ok {
        with_host(cx, |_, h| { h.sub.view_transitions.live.remove(&id); Ok(()) })?;
        caps[2].settle(cx, result(value))?;
    } else {
        activate(cx, id, caps[1])?;
    }
    Ok(JsValue::UNDEFINED)
}

/// Captures the state the update left, starts the animations and resolves `ready`.
fn activate(cx: &mut JsContext, id: u64, ready: Capability) -> JsResult<()> {
    let stop = with_host(cx, |_, h| {
        let Some((scope, document)) = h.sub.view_transitions.live.get(&id).map(|t| (t.scope, t.document)) else { return Ok(None) };
        if !h.media_playback.yt.page_visible { return Ok(Some(HIDDEN)); }
        h.vt_contain(scope, Some(None));
        h.ensure_layout_for_js();
        let stop = match h.vt_in(document, |h| h.vt_activate(scope)) {
            Some(done) => done.err(),
            None => h.vt_unfit(document, scope),
        };
        // Input and script meet the tree before the next frame.
        if stop.is_none() { h.vt_shoot(); }
        Ok(stop)
    })?;
    if let Some(stop) = stop {
        let reason = dom_error(cx, "InvalidStateError", stop);
        return skip(cx, id, reason);
    }
    with_host(cx, |_, h| {
        if let Some(t) = h.sub.view_transitions.live.get_mut(&id) { t.phase = Phase::Animating; }
        Ok(())
    })?;
    ready.settle(cx, Ok(JsValue::UNDEFINED))?;
    Ok(())
}

impl WebHost {
    /// Gives the originating element of `scope` the states behind `:active-view-transition` and
    /// `:active-view-transition-type()`.
    fn vt_publish_states(&mut self, scope: NodeId) {
        let Some(root) = self.vt_origin(scope) else { return };
        let st = &self.sub.view_transitions;
        let states = st.active.get(&scope).and_then(|id| st.live.get(id))
            .map(|t| std::iter::once(ACTIVE_STATE.to_owned()).chain(t.types.iter().map(|n| type_state(n))).collect());
        self.page.dom.set_custom_states(root, states.unwrap_or_default());
        // The user-agent rules for a scope are none the style invalidation looks for.
        if root != scope || !self.page.dom.is_connected(self.owner_document(scope), scope) { return; }
        self.page.dom.mark_element_snapshot_untracked(scope);
    }

    /// Takes the tree of transition `id` away, when it is its scope's active one.
    fn vt_clear(&mut self, id: u64) {
        let st = &mut self.sub.view_transitions;
        let Some(scope) = st.active.iter().find(|(_, &a)| a == id).map(|(&scope, _)| scope) else { return };
        st.active.remove(&scope);
        self.vt_contain(scope, None);
        let st = &mut self.sub.view_transitions;
        if st.drawings.remove(&scope).is_some() {
            st.stale = true;
            if st.drawings.is_empty() { st.lives.clear(); }
            self.paint_cache.invalidate_paint();
            self.dirty.paint = true;
        }
        self.vt_publish_states(scope);
    }
}

impl PageSession {


    fn vt_skip(&mut self, events: &mut Events, id: u64, name: &'static str, message: &'static str) {
        self.run_js_task(events, |cx| {
            let reason = dom_error(cx, name, message);
            skip(cx, id, reason)
        });
    }

    /// The lane's task: calls the update callbacks that are due, and skips the transitions a
    /// hidden page or a late callback ends.
    pub(crate) fn step_view_transitions(&mut self, events: &mut Events) {
        if self.host.sub.view_transitions.live.is_empty() { return; }
        let hidden = !self.host.media_playback.yt.page_visible;
        let now = self.host.clock.now();
        let ids: Vec<u64> = self.host.sub.view_transitions.live.keys().copied().collect();
        for id in ids {
            let Some(t) = self.host.sub.view_transitions.live.get(&id) else { continue };
            if hidden && t.phase != Phase::Skipped {
                self.vt_skip(events, id, "InvalidStateError", HIDDEN);
            } else if t.phase == Phase::Updating && now >= t.deadline {
                self.vt_skip(events, id, "TimeoutError", "Transition was aborted because of timeout in DOM update");
            }
            if self.host.sub.view_transitions.live.get(&id).is_some_and(Transition::callback_due) {
                self.run_js_task(events, |cx| run_update(cx, id));
            }
        }
    }

    /// Ends the transitions that nothing keeps going, before the animation frame callbacks.
    pub(crate) fn finish_view_transitions(&mut self, events: &mut Events) {
        if self.host.sub.view_transitions.active.is_empty() { return; }
        for (id, ..) in self.vt_active(Phase::Over) { self.vt_finish(events, id); }
    }

    /// The active transitions in `phase` with their scopes and documents, in the order they were made.
    fn vt_active(&self, phase: Phase) -> Vec<(u64, NodeId, NodeId)> {
        let st = &self.host.sub.view_transitions;
        st.live.iter().filter(|(id, t)| t.phase == phase && st.active.get(&t.scope) == Some(id)).map(|(&id, t)| (id, t.scope, t.document)).collect()
    }

    /// The transitions' part of a rendering update, once the documents are laid out: the frame
    /// of the running ones and whether something still animates them, and the old state of those
    /// that wait. `frame`: the animation frame callbacks of this update ran, or there were none.
    pub(crate) fn update_view_transitions(&mut self, measurer: &mut dyn TextMeasurer, events: &mut Events, frame: bool) {
        if self.host.sub.view_transitions.active.is_empty() { return; }
        let held = self.host.sub.view_transitions.holds_frames();
        let repainted = self.host.dirty.paint || self.host.sub.view_transitions.stale;
        self.host.sub.view_transitions.stale = repainted;
        for (id, scope, document) in self.vt_active(Phase::Animating) {
            let stop = match self.host.vt_in(document, |h| h.vt_check(scope, repainted)) {
                Some(checked) => checked.err(),
                None => self.host.vt_unfit(document, scope),
            };
            if let Some(stop) = stop { self.vt_stop(measurer, events, id, stop); }
        }
        self.host.vt_shoot();
        self.host.vt_sync();
        if frame {
            for (id, scope, _) in self.vt_active(Phase::Animating) {
                let waits = self.host.sub.view_transitions.live.get(&id).is_some_and(|t| t.waiting > 0);
                if !waits && !self.host.vt_animates(scope) { self.vt_phase(id, Phase::Over); }
            }
        }
        for (id, scope, document) in self.vt_active(Phase::Pending) {
            // The callbacks of skipped transitions change the old state first.
            let waits = held || !frame || self.host.sub.view_transitions.live.values().any(|t| t.document == document && t.phase == Phase::Skipped && t.callback_due());
            if waits { continue; }
            self.host.vt_shoot();
            let taken = match self.host.vt_in(document, |h| h.vt_capture_old(scope)) {
                Some(taken) => taken.err(),
                None => self.host.vt_unfit(document, scope),
            };
            self.vt_phase(id, Phase::Captured);
            if let Some(stop) = taken { self.vt_stop(measurer, events, id, stop); }
        }
        self.host.vt_shoot();
        self.host.vt_mark_paint();
    }

    fn vt_stop(&mut self, measurer: &mut dyn TextMeasurer, events: &mut Events, id: u64, stop: &'static str) {
        self.vt_skip(events, id, "InvalidStateError", stop);
        self.host.flush_layout(measurer);
        self.host.sub.view_transitions.stale |= self.host.dirty.paint;
    }

    fn vt_finish(&mut self, events: &mut Events, id: u64) {
        self.run_js_task(events, |cx| {
            let cap = with_host(cx, |_, h| {
                h.vt_clear(id);
                Ok(h.sub.view_transitions.live.remove(&id).map(|t| t.caps[2]))
            })?;
            if let Some(cap) = cap { cap.settle(cx, Ok(JsValue::UNDEFINED))?; }
            Ok(())
        });
    }

    fn vt_phase(&mut self, id: u64, phase: Phase) {
        if let Some(t) = self.host.sub.view_transitions.live.get_mut(&id) { t.phase = phase; }
    }
}

fn run_update(cx: &mut JsContext, id: u64) -> JsResult<()> {
    let found = with_host(cx, |_, h| {
        let now = h.clock.now();
        Ok(h.sub.view_transitions.live.get_mut(&id).map(|t| {
            (t.called, t.deadline) = (true, now + UPDATE_TIMEOUT_MS);
            if t.phase != Phase::Skipped { t.phase = Phase::Updating; }
            t.callback.take()
        }))
    })?;
    let Some(callback) = found else { return Ok(()) };
    let n = JsValue::number(id as f64);
    let Some(cb) = callback else { return settled(cx, JsValue::UNDEFINED, &[n, JsValue::TRUE, JsValue::UNDEFINED]).map(|_| ()) };
    cx.root(JsValue::from_obj(cb));
    let gone = with_host(cx, |vm, h| Ok(crate::frames_nav::callback_realm(vm, h, cb).is_some_and(|(doc, _)| !h.is_in_active_doc(doc))))?;
    let called = if gone { Err(dom_error(cx, "AbortError", "The window of the update callback is gone")) } else { cx.call(JsValue::from_obj(cb), JsValue::UNDEFINED, &[]) };
    match called {
        Ok(v) => {
            cx.root(v);
            let ok = hook(cx, 0, id, &[JsValue::TRUE])?;
            let err = hook(cx, 0, id, &[JsValue::FALSE])?;
            when_settled(cx, v, ok, err)
        }
        Err(JsException::Thrown(e)) => settled(cx, JsValue::UNDEFINED, &[n, JsValue::FALSE, e]).map(|_| ()),
        Err(e) => Err(e),
    }
}

/// `ViewTransitionTypeSet` (a WebIDL `setlike<CSSOMString>`) and the navigation transition
/// events (CSS View Transitions 2).
const PRELUDE: &str = r##"(function () {
"use strict";
const KEY = {}, SET = Symbol("set"), CHANGED = Symbol("changed");
const members = o => { const s = o?.[SET]; if (!s) throw new TypeError("Illegal invocation"); return s; };
class ViewTransitionTypeSet {
  constructor() {
    const [key, initial, changed] = arguments;
    if (key !== KEY) throw new TypeError("Illegal constructor");
    this[SET] = new Set(initial);
    this[CHANGED] = changed;
  }
  get size() { return members(this).size; }
  add(value) { members(this).add(String(value)); this[CHANGED]([...this[SET]]); return this; }
  delete(value) { const found = members(this).delete(String(value)); this[CHANGED]([...this[SET]]); return found; }
  has(value) { return members(this).has(String(value)); }
  clear() { members(this).clear(); this[CHANGED]([]); }
  entries() { return members(this).entries(); }
  keys() { return members(this).keys(); }
  values() { return members(this).values(); }
  forEach(callback, self = undefined) { members(this).forEach(v => callback.call(self, v, v, this)); }
}
const event = (name, keys) => {
  const INIT = Symbol(name);
  const C = class extends Event {
    constructor(type, init = undefined) {
      if (arguments.length < 1) throw new TypeError(name + " requires a type");
      super(type, init);
      this[INIT] = keys.map(k => init?.[k] ?? null);
    }
  };
  Object.defineProperty(C, "name", { value: name });
  Object.defineProperty(C, "length", { value: 1 });
  keys.forEach((k, i) => Object.defineProperty(C.prototype, k, Object.getOwnPropertyDescriptor({ get [k]() {
    if (!this || !(INIT in this)) throw new TypeError("Illegal invocation");
    return this[INIT][i];
  } }, k)));
  return C;
};
const all = { ViewTransitionTypeSet, PageSwapEvent: event("PageSwapEvent", ["activation", "viewTransition"]),
  PageRevealEvent: event("PageRevealEvent", ["viewTransition"]) };
for (const [name, C] of Object.entries(all)) {
  for (const key of Object.getOwnPropertyNames(C.prototype))
    if (key !== "constructor") Object.defineProperty(C.prototype, key, { enumerable: true });
  Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  Object.defineProperty(globalThis, name, { value: C, writable: true, configurable: true, enumerable: false });
}
Object.defineProperty(ViewTransitionTypeSet.prototype, Symbol.iterator,
  { value: ViewTransitionTypeSet.prototype.values, writable: true, configurable: true });
return { typeSet: (initial, changed) => new ViewTransitionTypeSet(KEY, initial, changed) };
})
"##;
