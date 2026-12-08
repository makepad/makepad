#![forbid(unsafe_code)]
//! Same-document View Transitions: `document.startViewTransition(updateCallback | { update })`
//! and `ViewTransition` (`updateCallbackDone`, `ready`, `finished`, `skipTransition()`).
//!
//! The runtime draws no transition pseudo-elements, so a transition is its promise lifecycle:
//! the update callback runs on the document's next turn; when its promise fulfils,
//! `updateCallbackDone` and then `ready` resolve, and `finished` resolves on the turn after (the
//! end of a zero-length animation). A callback that throws or rejects rejects all three with
//! its reason. `skipTransition()` before `ready` rejects `ready` with `AbortError` (marked
//! handled, as browsers do) while the callback still runs and `finished` follows it; starting a
//! new transition skips the active one.
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, internal, method, own, prop, with_host, WebHost};
use crate::locks_js::{bound, dom_error, native, when_settled};
use crate::messaging_js::{define_interface, dyn_id, illegal};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsException, JsValue, ObjId, ObjectKind};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase { Queued, Running, Finishing }

struct Transition {
    obj: ObjId,
    callback: Option<ObjId>,
    /// `updateCallbackDone`, `ready`, `finished`.
    caps: [Capability; 3],
    phase: Phase,
    ready_settled: bool,
}

/// The lane's state: one field of `PlatformSubsystems`.
#[derive(Default)]
pub(crate) struct VtState {
    class: Option<HostClassId>,
    settled_fn: Option<ObjId>,
    noop_fn: Option<ObjId>,
    live: BTreeMap<u64, Transition>,
    active: Option<u64>,
}

impl VtState {
    pub(crate) fn owns_class(&self, c: HostClassId) -> bool { self.class == Some(c) }
    pub(crate) fn trace_object(&mut self, _: HostClassId, _: u64, _: &mut GcTracer<'_>) {}
    pub(crate) fn finalize_object(&mut self, _: HostClassId, _: u64) {}

    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        for o in [self.settled_fn, self.noop_fn].into_iter().flatten() { tr.mark_obj(o); }
        for t in self.live.values() {
            tr.mark_obj(t.obj);
            if let Some(cb) = t.callback { tr.mark_obj(cb); }
            for c in t.caps { c.trace(tr); }
        }
    }

    pub(crate) fn has_pending_work(&self) -> bool { self.live.values().any(|t| t.phase != Phase::Running) }

    pub(crate) fn shutdown(&mut self) {
        self.live.clear();
        self.active = None;
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() { return; }
    let Some(&doc) = h.protos.get("Document") else { return };
    let st = &mut h.sub.view_transitions;
    st.class = Some(WebHost::register_dynamic_class(vm, "ViewTransition"));
    st.settled_fn = Some(native(vm, "", 3, settled));
    st.noop_fn = Some(native(vm, "", 0, |_, _, _| Ok(JsValue::UNDEFINED)));
    let vt = define_interface(vm, h, "ViewTransition", "", illegal);
    accessor(vm, vt, "updateCallbackDone", Some(|cx, t, _| slot(cx, t, 0)), None);
    accessor(vm, vt, "ready", Some(|cx, t, _| slot(cx, t, 1)), None);
    accessor(vm, vt, "finished", Some(|cx, t, _| slot(cx, t, 2)), None);
    method(vm, vt, "skipTransition", 0, |cx, t, _| {
        let id = this_id(cx, t)?;
        skip(cx, id)?;
        Ok(JsValue::UNDEFINED)
    });
    method(vm, doc, "startViewTransition", 0, start);
}

fn this_id(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| {
        let class = h.sub.view_transitions.class.unwrap_or(HostClassId(u32::MAX));
        dyn_id(vm, t, class).ok_or_else(|| vm.type_error("Illegal invocation"))
    })
}

fn slot(cx: &mut JsContext, t: JsValue, i: usize) -> JsResult<JsValue> {
    this_id(cx, t)?;
    Ok(internal(cx.vm, t, i))
}

/// `document.startViewTransition(callback)` or `({ update })`.
fn start(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let opt = arg(a, 0);
    let callback = if cx.vm.is_callable(opt) {
        opt
    } else if opt.is_object() {
        prop(cx, opt, "update")?
    } else if opt.is_nullish() {
        JsValue::UNDEFINED
    } else {
        return Err(cx.vm.type_error("startViewTransition: the argument is not a function or options"));
    };
    if !callback.is_nullish() && !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("startViewTransition: 'update' is not a function")); }
    let caps = [Capability::new(cx)?, Capability::new(cx)?, Capability::new(cx)?];
    // `ready` is marked as handled: a skipped transition does not report its rejection.
    let noop = with_host(cx, |_, h| Ok(h.sub.view_transitions.noop_fn))?;
    if let Some(noop) = noop {
        let then = own(cx.vm, cx.vm.realm.promise_proto, "then");
        cx.call(then, JsValue::from_obj(caps[1].promise()), &[JsValue::UNDEFINED, JsValue::from_obj(noop)])?;
    }
    let (obj, previous) = with_host(cx, |vm, h| {
        let id = h.fresh_id();
        let st = &mut h.sub.view_transitions;
        let class = st.class.unwrap_or(HostClassId(u32::MAX));
        let promises = caps.iter().map(|c| JsValue::from_obj(c.promise())).collect();
        let obj = vm.alloc_object(Some(h.protos["ViewTransition"]), ObjectKind::Host { class_id: class, data_id: id, internal: promises });
        let previous = st.active.replace(id);
        st.live.insert(id, Transition { obj, callback: callback.as_obj(), caps, phase: Phase::Queued, ready_settled: false });
        Ok((obj, previous))
    })?;
    cx.root(JsValue::from_obj(obj));
    if let Some(prev) = previous { skip(cx, prev)?; }
    Ok(JsValue::from_obj(obj))
}

/// `skipTransition()`: `ready` rejects with `AbortError` unless it has settled.
fn skip(cx: &mut JsContext, id: u64) -> JsResult<()> {
    let ready = with_host(cx, |_, h| {
        let st = &mut h.sub.view_transitions;
        if st.active == Some(id) { st.active = None; }
        Ok(st.live.get_mut(&id).filter(|t| !t.ready_settled).map(|t| { t.ready_settled = true; t.caps[1] }))
    })?;
    if let Some(cap) = ready {
        let e = dom_error(cx, "AbortError", "Transition was skipped");
        cap.settle(cx, Err(e))?;
    }
    Ok(())
}

/// The update callback's promise settled `(id, fulfilled, value)`.
fn settled(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = arg(a, 0).as_number().unwrap_or(0.) as u64;
    let (ok, value) = (cx.vm.truthy(arg(a, 1)), arg(a, 2));
    let found = with_host(cx, |_, h| {
        let st = &mut h.sub.view_transitions;
        let Some(t) = st.live.get_mut(&id) else { return Ok(None) };
        let ready = !std::mem::replace(&mut t.ready_settled, true);
        t.phase = Phase::Finishing;
        let caps = t.caps;
        if !ok {
            st.live.remove(&id);
            if st.active == Some(id) { st.active = None; }
        }
        Ok(Some((caps, ready)))
    })?;
    let Some((caps, ready)) = found else { return Ok(JsValue::UNDEFINED) };
    let result = |v: JsValue| if ok { Ok(JsValue::UNDEFINED) } else { Err(JsException::Thrown(v)) };
    caps[0].settle(cx, result(value))?;
    if ready { caps[1].settle(cx, result(value))?; }
    if !ok { caps[2].settle(cx, result(value))?; }
    Ok(JsValue::UNDEFINED)
}

impl PageSession {
    /// The lane's turn: run queued update callbacks, and finish transitions whose update is done.
    pub(crate) fn step_view_transitions(&mut self, events: &mut Events) {
        let st = &mut self.host.sub.view_transitions;
        let due: Vec<(u64, Phase)> = st.live.iter().filter(|(_, t)| t.phase != Phase::Running).map(|(&id, t)| (id, t.phase)).collect();
        if due.is_empty() { return; }
        for (id, phase) in due {
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { return };
            let result = js.with_context(Some(&mut self.host), |cx| {
                let mark = cx.root_mark();
                let r = if phase == Phase::Queued { run_update(cx, id) } else { finish(cx, id) };
                cx.root_reset(mark);
                r
            });
            self.record_ops();
            if let Err(e) = result { self.report_error(e); }
            self.microtasks(events);
        }
    }
}

fn run_update(cx: &mut JsContext, id: u64) -> JsResult<()> {
    let found = with_host(cx, |_, h| {
        let st = &mut h.sub.view_transitions;
        let fns = st.settled_fn;
        Ok(st.live.get_mut(&id).map(|t| { t.phase = Phase::Running; (t.callback, fns) }))
    })?;
    let Some((callback, Some(settle))) = found else { return Ok(()) };
    let n = JsValue::number(id as f64);
    let Some(cb) = callback else { return settled(cx, JsValue::UNDEFINED, &[n, JsValue::TRUE, JsValue::UNDEFINED]).map(|_| ()) };
    match cx.call(JsValue::from_obj(cb), JsValue::UNDEFINED, &[]) {
        Ok(v) => {
            cx.root(v);
            let ok = bound(cx.vm, settle, vec![n, JsValue::TRUE]);
            cx.root(ok);
            let err = bound(cx.vm, settle, vec![n, JsValue::FALSE]);
            when_settled(cx, v, ok, err)
        }
        Err(JsException::Thrown(e)) => settled(cx, JsValue::UNDEFINED, &[n, JsValue::FALSE, e]).map(|_| ()),
        Err(e) => Err(e),
    }
}

/// The (zero-length) animation is over: `finished` resolves.
fn finish(cx: &mut JsContext, id: u64) -> JsResult<()> {
    let cap = with_host(cx, |_, h| {
        let st = &mut h.sub.view_transitions;
        if st.active == Some(id) { st.active = None; }
        Ok(st.live.remove(&id).map(|t| t.caps[2]))
    })?;
    if let Some(cap) = cap { cap.settle(cx, Ok(JsValue::UNDEFINED))?; }
    Ok(())
}
