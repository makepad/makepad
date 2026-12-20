#![forbid(unsafe_code)]
//! `AbortController` and `AbortSignal` (`abort`, `timeout`, `any`, dependent signals, and abort hooks).
use crate::events_js::{dispatch, idl, LiveEvent};
use crate::fetch_js::option;
use crate::js_host::{accessor, arg, internal, method, own, host_parts, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ObjId};
use makepad_web_dom::NodeId;
use std::collections::{BTreeSet, HashSet, VecDeque};

pub(crate) struct AbortTimeout {
    pub due_ms: f64,
    pub signal_id: u64,
    pub signal_obj: ObjId,
}

pub(crate) enum AbortHook {
    RemoveDomListener(makepad_web_dom::ListenerId),
    RemoveTargetListener { target_id: u64, listener_id: u64 },
    RemoveFontListener(u64),
    RemoveWsListener { ws_id: u64, listener_id: u64 },
    RemoveReaderListener { reader_id: u64, listener_id: u64 },
    DependentSignal { signal_id: u64, signal_obj: ObjId },
    /// A specification "abort algorithm": runs before the signal's `abort` event.
    Algorithm(ObjId),
}

#[derive(Default)]
pub(crate) struct AbortState {
    pub aborted: bool,
    hooks: Vec<AbortHook>,
    // Weak host IDs. A response stream outlives the network job, but the
    // signal must not keep unread bytes alive after the stream is collected.
    pub(crate) response_streams: BTreeSet<u64>,
    // Weak source ids let the first abort release this dependent from its other sources.
    sources: Vec<u64>,
    pub reason: Option<JsValue>,
    owner_doc: Option<NodeId>,
}

impl AbortState {
    pub fn trace(&self, tr: &mut GcTracer) {
        for hook in &self.hooks {
            match hook {
                AbortHook::DependentSignal { signal_obj, .. } => tr.mark_obj(*signal_obj),
                AbortHook::Algorithm(f) => tr.mark_obj(*f),
                _ => {}
            }
        }
        if let Some(v) = self.reason {
            tr.mark_value(v);
        }
    }
}

pub(crate) fn new_abort_controller(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let (id, s) = new_signal(vm, h);
    Ok(h.alloc(vm, HostClass::AbortController, id, vec![s]))
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let signal_ctor = own(vm, vm.global, "AbortSignal").as_obj().unwrap();
    method(vm, signal_ctor, "abort", 0, static_abort);
    method(vm, signal_ctor, "timeout", 1, static_timeout);
    method(vm, signal_ctor, "any", 1, static_any);
    let p = h.bootstrap_root_proto("AbortController");
    accessor(
        vm,
        p,
        "signal",
        Some(|cx, t, _| {
            let (vm, h) = host_parts(cx)?;
            h.receiver_id(vm, t, HostClass::AbortController)?;
            Ok(internal(vm, t, 0))
        }),
        None,
    );
    method(vm, p, "abort", 0, abort);
    let p = h.bootstrap_root_proto("AbortSignal");
    accessor(vm, p, "aborted", Some(|cx, t, _| signal_prop(cx, t, "aborted")), None);
    accessor(vm, p, "reason", Some(|cx, t, _| signal_prop(cx, t, "reason")), None);
    crate::events_js::event_handlers!(vm, p, |cx: &mut JsContext, t, kind, set| {
        signal_prop(cx, t, "aborted")?;
        idl(cx, t, kind, set)
    }; "abort");
    method(vm, p, "throwIfAborted", 0, |cx, t, _| {
        let reason = signal_prop(cx, t, "reason")?;
        if reason.is_undefined() {
            Ok(reason)
        } else {
            Err(JsException::Thrown(reason))
        }
    });
}

fn signal_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::AbortSignal)?;
    let s = &h.host_aborts[&id];
    Ok(match key {
        "aborted" => JsValue::from_bool(s.aborted),
        _ => s.reason.unwrap_or(JsValue::UNDEFINED),
    })
}

pub(crate) fn parse_signal_opt(cx: &mut JsContext, opt: JsValue) -> JsResult<Option<u64>> {
    if !opt.is_object() { return Ok(None); }
    let sig = option(cx, opt, "signal")?;
    if sig.is_undefined() {
        Ok(None)
    } else {
        with_host(cx, |vm, h| h.receiver_id(vm, sig, HostClass::AbortSignal).map(Some))
    }
}

pub(crate) fn attach_abort_hook(h: &mut WebHost, sig_id: u64, hook: AbortHook) -> bool {
    let Some(s) = h.host_aborts.get_mut(&sig_id) else { return false; };
    if s.aborted { return false; }
    let dependent = match &hook {
        AbortHook::DependentSignal { signal_id, .. } => Some(*signal_id),
        _ => None,
    };
    s.hooks.push(hook);
    if let Some(id) = dependent {
        h.host_aborts.get_mut(&id).unwrap().sources.push(sig_id);
    }
    true
}

fn new_signal(vm: &mut Vm, h: &mut WebHost) -> (u64, JsValue) {
    let id = h.fresh_id();
    let owner_doc = crate::frames_nav::realm_doc(vm, h);
    h.host_aborts.insert(id, AbortState { owner_doc, ..Default::default() });
    // A frame's signal stops reaching listeners once its document is gone.
    if let Some(doc) = owner_doc { h.events.target_owner_frame.insert(id, doc); }
    (id, h.alloc(vm, HostClass::AbortSignal, id, vec![]))
}

pub(crate) fn dependent_signal(vm: &mut Vm, h: &mut WebHost, source: JsValue) -> JsValue {
    let (id, signal) = new_signal(vm, h);
    if let Some(parent) = h.try_id(vm, source, HostClass::AbortSignal) {
        if let Some(reason) = h.host_aborts[&parent].reason {
            let state = h.host_aborts.get_mut(&id).unwrap();
            state.reason = Some(reason);
            state.aborted = true;
        } else {
            attach_abort_hook(h, parent, AbortHook::DependentSignal { signal_id: id, signal_obj: signal.as_obj().unwrap() });
        }
    }
    signal
}

fn exception_reason(vm: &mut Vm, h: &WebHost, name: &str, msg: &str) -> JsValue {
    let JsException::Thrown(e) = h.dom_exception(vm, name, msg) else { unreachable!() };
    e
}

fn abort_reason(vm: &mut Vm, h: &WebHost, reason: JsValue) -> JsValue {
    if reason.is_undefined() { exception_reason(vm, h, "AbortError", "The operation was aborted") } else { reason }
}

fn static_abort(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let (id, sig) = new_signal(vm, h);
    let reason = abort_reason(vm, h, arg(a, 0));
    let state = h.host_aborts.get_mut(&id).unwrap();
    state.aborted = true;
    state.reason = Some(reason);
    Ok(sig)
}

fn static_timeout(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let ms = cx.to_number(arg(a, 0))?.trunc();
    if !ms.is_finite() || !(0.0..18_446_744_073_709_551_616.0).contains(&ms) {
        return Err(cx.vm.type_error("Timeout outside unsigned long long range"));
    }
    let (vm, h) = host_parts(cx)?;
    if !h.config.queue_holds((h.abort_timeouts.len() + 1) * std::mem::size_of::<(AbortTimeout, AbortState)>()) {
        return Err(vm.range_error("Too many timeouts"));
    }
    let (id, sig) = new_signal(vm, h);
    h.abort_timeouts.push(AbortTimeout { due_ms: h.clock.now() + ms, signal_id: id, signal_obj: sig.as_obj().unwrap() });
    if let Some(wake) = &h.config.wake { wake(); }
    Ok(sig)
}

fn static_any(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let roots = cx.vm.new_object();
    cx.root(JsValue::from_obj(roots));
    let mut inputs = Vec::new();
    let mut seen = HashSet::new();
    crate::web_apis::for_each_iterable(cx, arg(a, 0), |cx, v| {
        let id = with_host(cx, |vm, h| h.receiver_id(vm, v, HostClass::AbortSignal))?;
        if seen.insert(id) {
            let index = u32::try_from(inputs.len()).ok().and_then(makepad_js::Atom::from_index)
                .ok_or_else(|| cx.vm.range_error("Too many signals"))?;
            cx.vm.define_value(roots, index, v, makepad_js::PropFlags::DEFAULT);
            inputs.push(id);
        }
        Ok(())
    })?;
    let (vm, h) = host_parts(cx)?;
    let (id, sig) = new_signal(vm, h);
    if let Some(reason) = inputs.iter().find_map(|i| h.host_aborts[i].reason) {
        let state = h.host_aborts.get_mut(&id).unwrap();
        state.aborted = true;
        state.reason = Some(reason);
    } else {
        for source in inputs {
            attach_abort_hook(h, source, AbortHook::DependentSignal { signal_id: id, signal_obj: sig.as_obj().unwrap() });
        }
    }
    Ok(sig)
}

fn abort(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (id, signal, reason) = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::AbortController)?;
        Ok((id, internal(vm, t, 0), abort_reason(vm, h, arg(a, 0))))
    })?;
    trigger_abort(cx, id, signal, reason)?;
    Ok(JsValue::UNDEFINED)
}

fn signal_frame_active(h: &WebHost, id: u64) -> bool {
    h.host_aborts.get(&id).is_some_and(|s| s.owner_doc.is_none_or(|doc| h.is_active_doc(doc)))
}

pub(crate) fn trigger_abort(cx: &mut JsContext, sig_id: u64, signal: JsValue, reason: JsValue) -> JsResult<()> {
    cx.with_temp_roots(|cx| {
        cx.root(reason);
        let signals = with_host(cx, |vm, h| {
            let mut queue = VecDeque::from([(sig_id, signal)]);
            let mut work = Vec::new();
            let mut sources = HashSet::new();
            while let Some((id, sig)) = queue.pop_front() {
                let Some(state) = h.host_aborts.get_mut(&id) else { continue; };
                if state.aborted { continue; }
                state.aborted = true;
                state.reason = Some(reason);
                vm.temp_roots.push(sig);
                let hooks = std::mem::take(&mut state.hooks);
                sources.extend(std::mem::take(&mut state.sources));
                let mut algorithms = Vec::new();
                for hook in hooks {
                    match hook {
                        AbortHook::DependentSignal { signal_id, signal_obj } => queue.push_back((signal_id, JsValue::from_obj(signal_obj))),
                        AbortHook::RemoveDomListener(listener) => h.events.remove(&mut h.page.dom, listener),
                        AbortHook::RemoveTargetListener { target_id, listener_id } => crate::events_js::remove_target_listener(h, target_id, listener_id),
                        AbortHook::RemoveReaderListener { reader_id, listener_id } => crate::events_js::remove_target_listener(h, reader_id, listener_id),
                        AbortHook::RemoveFontListener(id) => crate::fonts_js::remove_listener(h, id),
                        AbortHook::RemoveWsListener { ws_id, listener_id } => crate::ws_js::remove_ws_listener(h, ws_id, listener_id),
                        AbortHook::Algorithm(f) => {
                            vm.temp_roots.push(JsValue::from_obj(f));
                            algorithms.push(f);
                        }
                    }
                }
                work.push((id, sig, algorithms));
            }
            if !sources.is_empty() {
                let aborted: HashSet<_> = work.iter().map(|(id, ..)| *id).collect();
                for source in sources {
                    if let Some(s) = h.host_aborts.get_mut(&source) {
                        s.hooks.retain(|hook| !matches!(hook, AbortHook::DependentSignal { signal_id, .. } if aborted.contains(signal_id)));
                    }
                }
            }
            Ok(work)
        })?;
        // What an algorithm throws reaches the caller, after every signal is done.
        let mut thrown = None;
        for (id, sig, algorithms) in signals {
            let (fetches, streams) = with_host(cx, |_, h| {
                let ids: Vec<_> = h.pending_fetches.iter().filter(|(_, p)| p.signal == sig).map(|(&id, _)| id).collect();
                let mut fetches = Vec::new();
                for fid in ids {
                    let p = h.pending_fetches.remove(&fid).unwrap();
                    if let Some(worker) = p.worker_id { h.worker.cancel_fetch(worker); }
                    fetches.push(p);
                }
                let streams = std::mem::take(&mut h.host_aborts.get_mut(&id).unwrap().response_streams);
                Ok((fetches, streams))
            })?;
            let failure = cx.with_temp_roots(|cx| {
                for p in &fetches { p.root(cx); }
                let mut failure = None;
                for f in algorithms {
                    if let Err(e) = cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[]) {
                        let JsException::Thrown(value) = e else { return Err(e) };
                        if thrown.is_none() && failure.is_none() { failure = Some(cx.root(value)); }
                    }
                }
                for p in fetches { p.cancel(cx, JsException::Thrown(reason))?; }
                for sid in streams { crate::streams_js::error_stream(cx, sid, reason)?; }
                let event = with_host(cx, |vm, h| {
                    if !signal_frame_active(h, id) { return Ok(None); }
                    Ok(Some(h.new_event(vm, "Event", LiveEvent::new("abort", false, false, JsValue::NULL)).1))
                })?;
                if let Some(event) = event { dispatch(cx, sig, event)?; }
                Ok(failure)
            })?;
            // The first exception outlives this signal's fetches and all subsequent dispatches.
            if let Some(value) = failure { thrown = Some(cx.root(value)); }
        }
        thrown.map_or(Ok(()), |value| Err(JsException::Thrown(value)))
    })
}

pub(crate) fn abort_due(due_ms: f64, now_ms: f64) -> bool {
    ((due_ms - now_ms) * 1_000_000.0).round() <= 0.0
}

impl PageSession {
    pub(crate) fn step_abort_timeouts(&mut self, events: &mut Events) {
        let now = self.host.clock.now();
        let mut due = Vec::new();
        self.host.abort_timeouts.retain(|t| {
            if !abort_due(t.due_ms, now) { return true; }
            due.push((t.due_ms, t.signal_id, t.signal_obj));
            false
        });
        if due.is_empty() { return; }
        self.host.firing_aborts.extend(due.iter().map(|t| t.2));
        due.sort_by(|a, b| a.0.total_cmp(&b.0));
        let doc = self.document;
        for (_, id, obj) in due {
            // An earlier abort listener may have removed or navigated this frame.
            if !signal_frame_active(&self.host, id) { continue; }
            let frame = self.host.host_aborts[&id].owner_doc.and_then(|doc| self.host.frames.frame_of_doc(doc));
            if !self.run_js_task(events, |cx| {
                crate::frames::with_frame(cx, Some(frame), |cx| {
                    let reason = with_host(cx, |vm, h| Ok(exception_reason(vm, h, "TimeoutError", "The operation timed out")))?;
                    trigger_abort(cx, id, JsValue::from_obj(obj), reason)
                })
            }) { break; }
            self.after_turn(events);
            if self.document != doc { return; }
        }
        self.host.firing_aborts.clear();
        self.host.abort_timeouts.retain(|t| self.host.host_aborts.get(&t.signal_id).is_some_and(|s| !s.aborted));
    }
}
