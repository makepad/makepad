#![forbid(unsafe_code)]
use crate::js_host::{accessor,arg,internal,method,prop,with_host,HostClass,WebHost};
use crate::session::{Events,PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer,JsContext,JsException,JsValue,ObjId};
use makepad_web_dom::NodeId;
use std::cell::Cell;
use std::collections::{BTreeMap,BTreeSet,HashMap};
use std::rc::Rc;
use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};

#[derive(Clone)]
pub(crate) struct PageClock {
    start: Instant,
    epoch_ms: f64,
    nav_lead_ms: f64,
    manual: Rc<Cell<Option<Duration>>>,
    anim_sample: Rc<Cell<Option<f64>>>,
}
impl PageClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            epoch_ms: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1000.0,
            nav_lead_ms: 0.0,
            manual: Rc::new(Cell::new(None)),
            anim_sample: Rc::new(Cell::new(None)),
        }
    }
    /// Includes the document fetch in high-resolution timestamps from this realm.
    pub fn set_nav_lead_ms(&mut self, lead_ms: f64) {
        self.nav_lead_ms = if lead_ms.is_finite() && lead_ms > 0.0 { lead_ms } else { 0.0 };
        self.anim_sample.set(None);
    }
    pub fn time_origin_ms(&self) -> f64 { self.epoch_ms - self.nav_lead_ms }
    pub fn now(&self) -> f64 {
        self.nav_lead_ms + self.manual.get().unwrap_or_else(|| self.start.elapsed()).as_secs_f64() * 1000.0
    }
    /// HR-Time §7 coarsened timestamp (5 µs resolution) shared by `performance.now()`
    /// and `Event.timeStamp`.
    pub fn coarsened_now(&self) -> f64 {
        (self.now() * 200.0).floor() / 200.0
    }
    /// Animation timeline clock (Web Animations §4.4.1): sampled once per frame/turn
    /// and held steady during synchronous JS execution to prevent mid-turn drift.
    pub fn anim_now(&self) -> f64 {
        if let Some(t) = self.anim_sample.get() {
            t
        } else {
            let t = self.now();
            self.anim_sample.set(Some(t));
            t
        }
    }
    pub fn refresh_anim(&self) {
        self.anim_sample.set(Some(self.now()));
    }
    pub fn date_now(&self) -> f64 { self.time_origin_ms() + self.now() }
    pub fn advance(&mut self, d: Duration) {
        let base = self.manual.get().unwrap_or_else(|| self.start.elapsed());
        let next = base.saturating_add(d);
        self.manual.set(Some(next));
        self.anim_sample.set(Some(self.nav_lead_ms + next.as_secs_f64() * 1000.0));
    }
}

#[derive(Clone)]
enum TimerAction {
    Callback(ObjId, Vec<JsValue>),
    Code(String),
    PostMessage { target_win: ObjId, data: JsValue, origin: JsValue, source_win: ObjId, ports: Vec<crate::structured_wire::PortId> },
}

#[derive(Clone)]
struct Timer {
    action: TimerAction, delay: u64, due: u64, interval: bool, nesting: u32, consecutive_aborts: u8,
    /// The child frame whose Window scheduled it (`None` = top-level) and that frame's load then.
    frame: Option<NodeId>, load_id: u64,
}

#[derive(Default)]
pub(crate) struct TimerQueue {
    entries: HashMap<u32,Timer>,
    order: BTreeSet<(u64,u32)>,
    next_id: u32,
    nesting: u32,
    idle: BTreeMap<u32, IdleCallback>,
    idle_timeouts: BTreeSet<(u64, u32)>,
    next_idle: u32,
    active_post_event: Option<JsValue>,
}

struct IdleCallback {
    callback: ObjId,
    timeout_at: Option<u64>,
    frame: Option<NodeId>,
    load_id: u64,
}

impl TimerQueue {
    pub fn next_wakeup(&self, now: f64) -> Option<Duration> {
        if !self.idle.is_empty() { return Some(Duration::ZERO); }
        self.order.first().map(|(due,_)| Duration::from_secs_f64(((*due as f64-now).max(0.0))/1000.0))
    }
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(ev) = self.active_post_event { tr.mark_value(ev); }
        for idle in self.idle.values() { tr.mark_obj(idle.callback); }
        for t in self.entries.values() {
            match &t.action {
                TimerAction::Callback(func, args) => {
                    tr.mark_obj(*func);
                    for &v in args { tr.mark_value(v); }
                }
                TimerAction::PostMessage { target_win, data, origin, source_win, .. } => {
                    tr.mark_obj(*target_win);
                    tr.mark_value(*data);
                    tr.mark_value(*origin);
                    tr.mark_obj(*source_win);
                }
                TimerAction::Code(_) => {}
            }
        }
    }
    pub fn schedule_post_message(&mut self, now: f64, target_win: ObjId, data: JsValue, origin: JsValue, source_win: ObjId, ports: Vec<crate::structured_wire::PortId>) {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        let due = now.max(0.) as u64;
        self.entries.insert(id, Timer {
            action: TimerAction::PostMessage { target_win, data, origin, source_win, ports },
            delay: 0, due, interval: false, nesting: 0, consecutive_aborts: 0, frame: None, load_id: 0,
        });
        self.order.insert((due, id));
    }
    fn remove(&mut self,id: u32) {
        if let Some(t) = self.entries.remove(&id) { self.order.remove(&(t.due,id)); }
    }
    fn remove_idle(&mut self, id: u32) -> Option<IdleCallback> {
        let idle = self.idle.remove(&id)?;
        if let Some(due) = idle.timeout_at { self.idle_timeouts.remove(&(due, id)); }
        Some(idle)
    }
}

/// The frame `t` schedules for, and that frame's current load (`0` for the top-level).
fn scheduling_frame(vm: &Vm, h: &WebHost, t: JsValue) -> (Option<NodeId>, u64) {
    let frame = crate::frames::window_receiver_frame(vm, h, t);
    (frame, frame.and_then(|f| h.frames.by_iframe.get(&f).map(|st| st.load_id)).unwrap_or(0))
}

impl WebHost {
    /// Whether a callback scheduled by `frame` at `load_id` still has its document.
    fn timer_frame_live(&self, frame: Option<NodeId>, load_id: u64) -> bool {
        frame.is_none_or(|f| self.frames.by_iframe.get(&f).is_some_and(|st| st.active && st.load_id == load_id)
            && self.is_in_active_doc(f))
    }
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let global = vm.global;
    method(vm,global,"setTimeout",1,schedule::<false>);
    method(vm,global,"setInterval",1,schedule::<true>);
    method(vm,global,"clearTimeout",1,cancel);
    method(vm,global,"clearInterval",1,cancel);
    if h.config.wire_profile == crate::WireProfile::SafariMacOs { return; }
    method(vm,global,"requestIdleCallback",1,request_idle);
    method(vm,global,"cancelIdleCallback",1,|cx, _, a| {
        let id = cx.to_uint32(arg(a, 0))?;
        with_host(cx, |_, h| { h.timers.remove_idle(id); Ok(JsValue::UNDEFINED) })
    });
    let proto = h.protos["IdleDeadline"];
    accessor(vm, proto, "didTimeout", Some(|cx, t, _| idle_deadline(cx, t, true)), None);
    method(vm, proto, "timeRemaining", 0, |cx, t, _| idle_deadline(cx, t, false));
    // queueMicrotask and Promise jobs already share the engine's FIFO queue.
}
fn request_idle(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let callback = arg(a, 0);
    if !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("Expected an idle callback")); }
    let options = arg(a, 1);
    let timeout = if options.is_nullish() { 0 } else {
        if !options.is_object() { return Err(cx.vm.type_error("Expected IdleRequestOptions")); }
        let timeout = prop(cx, options, "timeout")?;
        cx.to_uint32(timeout)?
    };
    with_host(cx, |vm, h| {
        let q = &mut h.timers;
        if q.idle.len() >= h.config.max_timers { return Err(vm.range_error("Idle callback limit exceeded")); }
        loop {
            q.next_idle = q.next_idle.wrapping_add(1).max(1);
            if !q.idle.contains_key(&q.next_idle) { break; }
        }
        let id = q.next_idle;
        let timeout_at = (timeout > 0).then(|| (h.clock.now() + f64::from(timeout)).ceil() as u64);
        let (frame, load_id) = scheduling_frame(vm, h, t);
        let q = &mut h.timers;
        if let Some(due) = timeout_at { q.idle_timeouts.insert((due, id)); }
        q.idle.insert(id, IdleCallback { callback: callback.as_obj().unwrap(), timeout_at, frame, load_id });
        Ok(JsValue::number(f64::from(id)))
    })
}

fn idle_deadline(cx: &mut JsContext, receiver: JsValue, did_timeout: bool) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        h.receiver_id(vm, receiver, HostClass::IdleDeadline)?;
        let end = internal(vm, receiver, 0).as_number().unwrap();
        Ok(if did_timeout { JsValue::from_bool(end < 0.) }
           else { JsValue::number((end - h.clock.now()).max(0.)) })
    })
}
fn schedule<const INTERVAL: bool>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cb = arg(a,0);
    let action = if cx.vm.is_callable(cb) {
        TimerAction::Callback(cb.as_obj().unwrap(), a.get(2..).unwrap_or_default().to_vec())
    } else {
        TimerAction::Code(crate::trusted_types_js::verify_script(cx, cb, if INTERVAL { "Window setInterval" } else { "Window setTimeout" })?)
    };
    let delay = cx.to_integer(arg(a,1))?.clamp(0.0, f64::from(i32::MAX)) as u64;
    with_host(cx,|vm,h| {
        let (frame, load_id) = scheduling_frame(vm, h, t);
        let q = &mut h.timers;
        if q.entries.len() >= h.config.max_timers { return Err(vm.range_error("Timer limit exceeded")); }
        let delay = if q.nesting >= 5 { delay.max(4) } else { delay };
        let due = (h.clock.now() as u64).saturating_add(delay);
        loop {
            q.next_id = q.next_id.wrapping_add(1).max(1);
            if !q.entries.contains_key(&q.next_id) {break;}
        }
        let id = q.next_id;
        q.entries.insert(id,Timer { action, delay, due, interval:INTERVAL, nesting:q.nesting.saturating_add(1), consecutive_aborts:0, frame, load_id });
        q.order.insert((due,id));
        Ok(JsValue::number(f64::from(id)))
    })
}
fn cancel(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = cx.to_integer(arg(a,0))? as u32;
    with_host(cx,|_,h| { h.timers.remove(id); Ok(JsValue::UNDEFINED) })
}
impl PageSession {
    /// One idle task per event loop turn. An expired timeout can run even
    /// when a timer is due; otherwise yield to scheduled work and the next frame.
    pub(crate) fn run_idle_callback(&mut self, events: &mut Events) -> bool {
        if self.host.timers.idle.is_empty() { return false; }
        let now = self.host.clock.now();
        let frame_pending = self.has_pending_raf();
        let q = &mut self.host.timers;
        let expired = q.idle_timeouts.first().filter(|(at, _)| *at as f64 <= now);
        let (id, end) = if let Some(&(_, id)) = expired { (id, -1.) } else {
            // Idle periods last at most 50 ms, or one refresh when frames are pending.
            let mut end = now + if frame_pending { 1000. / 60. } else { 50. };
            if let Some(&(timer, _)) = q.order.first() { end = end.min(timer as f64); }
            if end <= now { return false; }
            (*q.idle.first_key_value().unwrap().0, end)
        };
        let idle = q.remove_idle(id).unwrap();
        // A callback of a frame whose document is gone never runs.
        if !self.host.timer_frame_live(idle.frame, idle.load_id) { return false; }
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = &mut self.js else { return false };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            let cb = cx.root(JsValue::from_obj(idle.callback));
            let result = with_host(cx, |vm, h| {
                Ok(h.alloc(vm, HostClass::IdleDeadline, 0, vec![JsValue::number(end)]))
            }).and_then(|deadline| crate::frames::with_frame(cx, idle.frame.map(Some), |cx| cx.call(cb, JsValue::UNDEFINED, &[deadline])));
            cx.root_reset(mark);
            result
        });
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        self.microtasks(events);
        true
    }

    pub(crate) fn run_timers(&mut self, events: &mut Events) {
        const MAX_TIMERS_PER_POLL: usize = 32;
        let doc = self.document;
        for _ in 0..MAX_TIMERS_PER_POLL {
            let now = self.host.clock.now() as u64;
            let q = &mut self.host.timers;
            let Some(&(due,id)) = q.order.first() else { break };
            if due > now { break; }
            let timer = q.entries[&id].clone();
            q.order.remove(&(due,id));
            // A timer of a frame whose document is gone is dropped, so no dead interval spins.
            if !self.host.timer_frame_live(timer.frame, timer.load_id) {
                self.host.timers.entries.remove(&id);
                self.host.timers.nesting = 0;
                continue;
            }
            let q = &mut self.host.timers;
            if timer.interval {
                let t = q.entries.get_mut(&id).unwrap();
                t.nesting = t.nesting.saturating_add(1);
                let step = if t.nesting >= 5 { t.delay.max(4) } else { t.delay };
                t.due = now.saturating_add(step);
                q.order.insert((t.due,id));
            } else { q.entries.remove(&id); }
            q.nesting = timer.nesting;
            self.host.clock.refresh_anim();
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { break };
            let url = self.url.clone();
            let frame = timer.frame;
            let result = match &timer.action {
                // A frame's callback runs with that frame's Window as the global and `this`.
                TimerAction::Callback(func, args) => js.with_context(Some(&mut self.host),|cx| {
                    crate::frames::with_frame(cx, frame.map(Some), |cx| {
                        let window = JsValue::from_obj(cx.vm.global);
                        cx.call(JsValue::from_obj(*func),window,args)
                    })
                }).map(|_| ()),
                TimerAction::Code(code) => match frame {
                    Some(f) => {
                        let frame_url = self.host.frames.by_iframe.get(&f).map_or_else(String::new, |st| st.url.to_string());
                        js.with_context(Some(&mut self.host), |cx| crate::frames::eval_in_frame(cx, f, code, &frame_url))
                    }
                    None => js.eval_with_host(code, &url, &mut self.host).map(|_| ()),
                },
                TimerAction::PostMessage { target_win, data, origin, source_win, ports } => {
                    self.deliver_post_message(*target_win, *data, *origin, *source_win, ports, events);
                    self.after_turn(events);
                    if self.document != doc { break; }
                    continue;
                }
            };
            self.record_ops();
            self.host.timers.nesting = 0;
            if let Some(t) = self.host.timers.entries.get_mut(&id) {
                t.consecutive_aborts = if result == Err(JsException::BudgetExceeded) { t.consecutive_aborts+1 } else {0};
                if t.consecutive_aborts >= 3 {
                    self.host.timers.remove(id);
                    self.host.console(3,"Interval canceled after three consecutive budget aborts".into());
                }
            }
            if let Err(e) = result { self.report_script_error(e, &url, 1, 1); }
            self.microtasks(events);
            self.after_turn(events);
            if self.document != doc { break; }
        }
    }

    /// Delivers a queued `window.postMessage` task, performing a microtask checkpoint
    /// after each `"message"` listener (HTML §8.1.7.3 clean up after running a callback).
    fn deliver_post_message(&mut self, target_win: ObjId, data: JsValue, origin: JsValue, source_win: ObjId, port_ids: &[crate::structured_wire::PortId], events: &mut Events) {
        use crate::events_js::LiveEvent;
        use crate::js_host::field;
        use makepad_web_dom::EventPhase;
        let doc = self.document;
        let Some(js) = &mut self.js else { return };
        let setup = js.with_context(Some(&mut self.host), |cx| {
            with_host(cx, |vm, h| {
                let win_frame = h.frames.by_window.get(&target_win).copied();
                if let Some(f) = win_frame {
                    if !h.frames.by_iframe.get(&f).is_some_and(|st| st.active) {
                        return Ok(None);
                    }
                }
                let (eid, ev) = h.new_event(vm, "MessageEvent", LiveEvent::new("message", false, false, JsValue::NULL));
                let obj = ev.as_obj().unwrap();
                field(vm, obj, "data", data);
                field(vm, obj, "origin", origin);
                let empty = vm.new_string("");
                field(vm, obj, "lastEventId", empty);
                field(vm, obj, "source", JsValue::from_obj(source_win));
                let ports = crate::messaging_js::take_ports(h, port_ids);
                let ports = JsValue::from_obj(vm.new_array(ports));
                field(vm, obj, "ports", ports);
                let ids = h.events.window_listener_ids(win_frame, "message");
                let live = h.live_events.get_mut(&eid).unwrap();
                live.dispatching = true;
                live.target = JsValue::from_obj(target_win);
                live.event.phase = EventPhase::AtTarget;
                live.has_window = true;
                h.event_dispatch_depth += 1;
                h.timers.active_post_event = Some(ev);
                Ok(Some((eid, ev, ids, win_frame)))
            })
        });
        let Ok(Some((eid, ev, ids, win_frame))) = setup else { return };
        let target_val = JsValue::from_obj(target_win);
        for id in ids {
            if self.document != doc { break; }
            if self.host.live_events.get(&eid).is_none_or(|e| e.stop_immediate) { break; }
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { break };
            // The listener runs in the realm of the window the message was posted to.
            let res = js.with_context(Some(&mut self.host), |cx| {
                let prev = with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, win_frame)))?;
                let r = crate::events_js::invoke(cx, id, ev, eid, target_val, false);
                let _ = with_host(cx, |vm, h| { crate::frames::switch_frame(vm, h, prev); Ok(()) });
                r
            });
            self.record_ops();
            if let Err(e) = res { self.report_error(e); }
            self.microtasks(events);
        }
        if self.document == doc {
            if let Some(e) = self.host.live_events.get_mut(&eid) {
                e.finish_dispatch();
                e.target = target_val;
            }
            self.host.event_dispatch_depth = self.host.event_dispatch_depth.saturating_sub(1);
            self.host.timers.active_post_event = None;
        }
    }
}
