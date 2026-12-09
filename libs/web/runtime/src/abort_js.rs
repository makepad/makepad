#![forbid(unsafe_code)]
//! `AbortController` and `AbortSignal` (`abort`, `timeout`, `any`, dependent signals, and abort hooks).
use crate::fetch_js::option;
use crate::js_host::{accessor, arg, internal, method, own, prop, report_throw, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ObjId};
use makepad_web_dom::NodeId;
use std::collections::{HashSet, VecDeque};

pub(crate) struct AbortTimeout {
    pub due_ms: f64,
    pub signal_id: u64,
    pub signal_obj: ObjId,
    pub frame: Option<NodeId>,
}

pub(crate) enum AbortHook {
    RemoveDomListener(makepad_web_dom::ListenerId),
    RemoveTargetListener { target_id: u64, listener_id: u64 },
    RemoveFontListener(u64),
    RemoveWsListener { ws_id: u64, listener_id: u64 },
    RemoveReaderListener { reader_id: u64, listener_id: u64 },
    DependentSignal { signal_id: u64, signal_obj: ObjId },
}

#[derive(Default)]
pub(crate) struct AbortState {
    pub aborted: bool,
    hooks: Vec<AbortHook>,
    // Weak source ids let the first abort release this dependent from its other sources.
    sources: Vec<u64>,
    pub reason: Option<JsValue>,
    listeners: Vec<(ObjId, bool, bool)>,
    onabort: Option<ObjId>,
    pub owner_frame: Option<NodeId>,
}

impl AbortState {
    pub fn trace(&self, tr: &mut GcTracer) {
        for hook in &self.hooks {
            if let AbortHook::DependentSignal { signal_obj, .. } = hook {
                tr.mark_obj(*signal_obj);
            }
        }
        if let Some(v) = self.reason {
            tr.mark_value(v);
        }
        for &(cb, _, _) in &self.listeners {
            tr.mark_obj(cb);
        }
        if let Some(cb) = self.onabort {
            tr.mark_obj(cb);
        }
    }
}

pub(crate) fn new_abort_controller(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = h.fresh_id();
        h.host_aborts.insert(id, AbortState { owner_frame: h.frames.active_frame, ..Default::default() });
        let s = h.alloc(vm, HostClass::AbortSignal, id, vec![]);
        Ok(h.alloc(vm, HostClass::AbortController, id, vec![s]))
    })
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let signal_ctor = own(vm, vm.global, "AbortSignal").as_obj().unwrap();
    method(vm, signal_ctor, "abort", 0, static_abort);
    method(vm, signal_ctor, "timeout", 1, static_timeout);
    method(vm, signal_ctor, "any", 1, static_any);
    let p = h.protos["AbortController"];
    accessor(
        vm,
        p,
        "signal",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                h.receiver_id(vm, t, HostClass::AbortController)?;
                Ok(internal(vm, t, 0))
            })
        }),
        None,
    );
    method(vm, p, "abort", 0, abort);
    let p = h.protos["AbortSignal"];
    accessor(vm, p, "aborted", Some(|cx, t, _| signal_prop(cx, t, "aborted")), None);
    accessor(vm, p, "reason", Some(|cx, t, _| signal_prop(cx, t, "reason")), None);
    accessor(
        vm,
        p,
        "onabort",
        Some(|cx, t, _| signal_prop(cx, t, "onabort")),
        Some(|cx, t, a| {
            with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, t, HostClass::AbortSignal)?;
                let v = arg(a, 0);
                h.host_aborts.get_mut(&id).unwrap().onabort = v.as_obj().filter(|_| vm.is_callable(v));
                Ok(JsValue::UNDEFINED)
            })
        }),
    );
    method(vm, p, "addEventListener", 2, |cx, t, a| signal_listener(cx, t, a, true));
    method(vm, p, "removeEventListener", 2, |cx, t, a| signal_listener(cx, t, a, false));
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
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::AbortSignal)?;
        let s = &h.host_aborts[&id];
        Ok(match key {
            "aborted" => JsValue::from_bool(s.aborted),
            "onabort" => s.onabort.map_or(JsValue::NULL, JsValue::from_obj),
            _ => s.reason.unwrap_or(JsValue::UNDEFINED),
        })
    })
}

fn signal_listener(cx: &mut JsContext, t: JsValue, a: &[JsValue], add: bool) -> JsResult<JsValue> {
    let kind = cx.to_string(arg(a, 0))?;
    if &*kind != "abort" {
        let et_fn = with_host(cx, |vm, h| Ok(own(vm, h.protos["EventTarget"], if add { "addEventListener" } else { "removeEventListener" })))?;
        return cx.call(et_fn, t, a);
    }
    let cb = arg(a, 1);
    let opt = arg(a, 2);
    let capture = if opt.is_object() {
        let v = prop(cx, opt, "capture")?;
        cx.vm.truthy(v)
    } else {
        cx.vm.truthy(opt)
    };
    let once = if opt.is_object() && add {
        let v = prop(cx, opt, "once")?;
        cx.vm.truthy(v)
    } else {
        false
    };
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::AbortSignal)?;
        if &*kind == "abort" && vm.is_callable(cb) {
            let cb = cb.as_obj().unwrap();
            let list = &mut h.host_aborts.get_mut(&id).unwrap().listeners;
            if let Some(i) = list.iter().position(|&(f, c, _)| f == cb && c == capture) {
                if !add {
                    list.remove(i);
                }
            } else if add {
                list.push((cb, capture, once));
            }
        }
        Ok(JsValue::UNDEFINED)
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
    h.host_aborts.insert(id, AbortState { owner_frame: h.frames.active_frame, ..Default::default() });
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
    with_host(cx, |vm, h| {
        let (id, sig) = new_signal(vm, h);
        let reason = abort_reason(vm, h, arg(a, 0));
        let state = h.host_aborts.get_mut(&id).unwrap();
        state.aborted = true;
        state.reason = Some(reason);
        Ok(sig)
    })
}

fn static_timeout(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let ms = cx.to_number(arg(a, 0))?.trunc();
    if !ms.is_finite() || !(0.0..18_446_744_073_709_551_616.0).contains(&ms) {
        return Err(cx.vm.type_error("Timeout outside unsigned long long range"));
    }
    with_host(cx, |vm, h| {
        if h.abort_timeouts.len() >= h.config.max_timers { return Err(vm.range_error("Timer limit exceeded")); }
        let frame = t.as_obj()
            .and_then(|o| own(vm, o, "__makepadFrameId").as_number())
            .filter(|&n| n > 0.0)
            .map(|n| crate::shadow_js::node_id(n as u64))
            .or(h.frames.active_frame);
        let (id, sig) = new_signal(vm, h);
        h.abort_timeouts.push(AbortTimeout { due_ms: h.clock.now() + ms, signal_id: id, signal_obj: sig.as_obj().unwrap(), frame });
        if let Some(wake) = &h.config.wake { wake(); }
        Ok(sig)
    })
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
    with_host(cx, |vm, h| {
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
    })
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
    let Some(f) = h.host_aborts.get(&id).and_then(|s| s.owner_frame) else { return true };
    h.frames.by_iframe.get(&f).is_some_and(|st| st.active) && h.is_in_active_doc(f)
}

pub(crate) fn trigger_abort(cx: &mut JsContext, sig_id: u64, signal: JsValue, reason: JsValue) -> JsResult<()> {
    let mark = cx.root_mark();
    cx.root(reason);
    let result = (|| {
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
                for hook in hooks {
                    match hook {
                        AbortHook::DependentSignal { signal_id, signal_obj } => queue.push_back((signal_id, JsValue::from_obj(signal_obj))),
                        AbortHook::RemoveDomListener(listener) => h.events.remove(&mut h.page.dom, listener),
                        AbortHook::RemoveTargetListener { target_id, listener_id } => crate::events_js::remove_target_listener(h, target_id, listener_id),
                        AbortHook::RemoveReaderListener { reader_id, listener_id } => crate::events_js::remove_target_listener(h, reader_id, listener_id),
                        AbortHook::RemoveFontListener(id) => crate::fonts_js::remove_listener(h, id),
                        AbortHook::RemoveWsListener { ws_id, listener_id } => crate::ws_js::remove_ws_listener(h, ws_id, listener_id),
                    }
                }
                work.push((id, sig));
            }
            if !sources.is_empty() {
                let aborted: HashSet<_> = work.iter().map(|(id, _)| *id).collect();
                for source in sources {
                    if let Some(s) = h.host_aborts.get_mut(&source) {
                        s.hooks.retain(|hook| !matches!(hook, AbortHook::DependentSignal { signal_id, .. } if aborted.contains(signal_id)));
                    }
                }
            }
            Ok(work)
        })?;
        for (id, sig) in signals {
            let (caps, callbacks, eid, event, win_id, prev_current) = with_host(cx, |vm, h| {
                let ids: Vec<_> = h.pending_fetches.iter().filter(|(_, p)| p.signal == sig).map(|(&id, _)| id).collect();
                let mut caps = Vec::new();
                for fid in ids {
                    let p = h.pending_fetches.remove(&fid).unwrap();
                    if let Some(worker) = p.worker_id { h.worker.cancel_fetch(worker); }
                    caps.push(p.capability);
                }
                let mut event = crate::events_js::LiveEvent::new("abort", false, false, JsValue::NULL);
                event.target = sig;
                event.current = sig;
                event.event.phase = makepad_web_dom::EventPhase::AtTarget;
                event.dispatching = true;
                let (eid, ev) = h.new_event(vm, "Event", event);
                let win_id = h.frames.active_frame
                    .and_then(|f| h.frames.by_iframe.get(&f).and_then(|st| st.window()))
                    .unwrap_or_else(|| h.frames.root_global_or(vm));
                let prev = h.events.current_events.insert(win_id, ev);
                h.event_dispatch_depth += 1;
                Ok((caps, h.host_aborts[&id].listeners.clone(), eid, ev, win_id, prev))
            })?;
            let evt_mark = cx.root_mark();
            cx.root(event);
            for cap in &caps { cap.root(cx); }
            let fired = (|| {
                for cap in caps { cap.settle(cx, Err(JsException::Thrown(reason)))?; }
                for (f, capture, once) in callbacks {
                    let live = with_host(cx, |_, h| {
                        if h.live_events[&eid].stop_immediate || !signal_frame_active(h, id) { return Ok(false); }
                        let s = h.host_aborts.get_mut(&id).unwrap();
                        let Some(i) = s.listeners.iter().position(|&(cb, c, _)| cb == f && c == capture) else { return Ok(false); };
                        if once { s.listeners.remove(i); }
                        Ok(true)
                    })?;
                    if live { invoke_abort(cx, f, sig, event)?; }
                }
                let onabort = with_host(cx, |_, h| {
                    if h.live_events[&eid].stop_immediate || !signal_frame_active(h, id) { return Ok(None); }
                    Ok(h.host_aborts[&id].onabort)
                })?;
                if let Some(f) = onabort { invoke_abort(cx, f, sig, event)?; }
                Ok(())
            })();
            with_host(cx, |_, h| {
                if let Some(p) = prev_current { h.events.current_events.insert(win_id, p); }
                else { h.events.current_events.remove(&win_id); }
                h.event_dispatch_depth -= 1;
                h.live_events.get_mut(&eid).unwrap().finish_dispatch();
                Ok(())
            })?;
            cx.root_reset(evt_mark);
            fired?;
        }
        Ok(())
    })();
    cx.root_reset(mark);
    result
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
            due.push((t.due_ms, t.signal_id, t.signal_obj, t.frame));
            false
        });
        if due.is_empty() { return; }
        due.retain(|t| {
            t.3.is_none_or(|f| self.host.frames.by_iframe.get(&f).is_some_and(|st| st.active && self.host.is_in_active_doc(f)))
        });
        if due.is_empty() { return; }
        self.host.firing_aborts.extend(due.iter().map(|t| t.2));
        due.sort_by(|a, b| a.0.total_cmp(&b.0));
        let doc = self.document;
        for (_, id, obj, _) in due {
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { break; };
            let fired = js.with_context(Some(&mut self.host), |cx| {
                let reason = with_host(cx, |vm, h| Ok(exception_reason(vm, h, "TimeoutError", "The operation timed out")))?;
                trigger_abort(cx, id, JsValue::from_obj(obj), reason)
            });
            self.record_ops();
            if let Err(e) = fired { self.report_error(e); }
            self.microtasks(events);
            self.after_turn(events);
            if self.document != doc { return; }
        }
        self.host.firing_aborts.clear();
        self.host.abort_timeouts.retain(|t| self.host.host_aborts.get(&t.signal_id).is_some_and(|s| !s.aborted));
    }
}

fn invoke_abort(cx: &mut JsContext, f: ObjId, signal: JsValue, event: JsValue) -> JsResult<()> {
    match cx.call(JsValue::from_obj(f), signal, &[event]) {
        Err(JsException::Thrown(e)) => {
            cx.root(e);
            report_throw(cx, e)
        }
        other => other.map(|_| ()),
    }
}
