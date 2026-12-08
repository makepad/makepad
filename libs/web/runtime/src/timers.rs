use crate::js_host::{accessor,arg,internal,method,prop,with_host,HostClass,WebHost};
use crate::session::{Events,PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer,JsContext,JsException,JsValue,ObjId};
use std::cell::Cell;
use std::collections::{BTreeMap,BTreeSet,HashMap};
use std::rc::Rc;
use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};

#[derive(Clone)]
pub(crate) struct PageClock {
    start: Instant,
    epoch_ms: f64,
    manual: Rc<Cell<Option<Duration>>>,
}
impl PageClock {
    pub fn new() -> Self {
        Self { start: Instant::now(), epoch_ms: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()*1000.0,
            manual: Rc::new(Cell::new(None)) }
    }
    pub fn now(&self) -> f64 {
        self.manual.get().unwrap_or_else(|| self.start.elapsed()).as_secs_f64() * 1000.0
    }
    pub fn date_now(&self) -> f64 { self.epoch_ms+self.now() }
    pub fn advance(&mut self, d: Duration) {
        let base = self.manual.get().unwrap_or_else(|| self.start.elapsed());
        self.manual.set(Some(base.saturating_add(d)));
    }
}

#[derive(Clone)]
struct Timer {
    func: ObjId, args: Vec<JsValue>, delay: u64, due: u64, interval: bool, nesting: u32, consecutive_aborts: u8,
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
}

struct IdleCallback {
    callback: ObjId,
    timeout_at: Option<u64>,
}

impl TimerQueue {
    pub fn next_wakeup(&self, now: f64) -> Option<Duration> {
        if !self.idle.is_empty() { return Some(Duration::ZERO); }
        self.order.first().map(|(due,_)| Duration::from_secs_f64(((*due as f64-now).max(0.0))/1000.0))
    }
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        for idle in self.idle.values() { tr.mark_obj(idle.callback); }
        for t in self.entries.values() { tr.mark_obj(t.func); for &v in &t.args { tr.mark_value(v); } }
    }
    fn remove(&mut self,id: u32) {
        if let Some(t) = self.entries.remove(&id) { self.order.remove(&(t.due,id)); }
    }
    fn remove_idle(&mut self, id: u32) -> Option<ObjId> {
        let idle = self.idle.remove(&id)?;
        if let Some(due) = idle.timeout_at { self.idle_timeouts.remove(&(due, id)); }
        Some(idle.callback)
    }
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let global = vm.global;
    method(vm,global,"setTimeout",1,schedule::<false>);
    method(vm,global,"setInterval",1,schedule::<true>);
    method(vm,global,"clearTimeout",1,cancel);
    method(vm,global,"clearInterval",1,cancel);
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
fn request_idle(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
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
        if let Some(due) = timeout_at { q.idle_timeouts.insert((due, id)); }
        q.idle.insert(id, IdleCallback { callback: callback.as_obj().unwrap(), timeout_at });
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
fn schedule<const INTERVAL: bool>(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cb = arg(a,0);
    if !cx.vm.is_callable(cb) { return Err(cx.vm.type_error("Timer callback must be callable")); }
    let delay = cx.to_integer(arg(a,1))?.clamp(0.0, f64::from(i32::MAX)) as u64;
    with_host(cx,|vm,h| {
        let q = &mut h.timers;
        if q.entries.len() >= h.config.max_timers { return Err(vm.range_error("Timer limit exceeded")); }
        let delay = if q.nesting >= 5 { delay.max(4) } else { delay };
        let due = (h.clock.now() as u64).saturating_add(delay);
        loop {
            q.next_id = q.next_id.wrapping_add(1).max(1);
            if !q.entries.contains_key(&q.next_id) {break;}
        }
        let id = q.next_id;
        q.entries.insert(id,Timer { func: cb.as_obj().unwrap(),args:a.get(2..).unwrap_or_default().to_vec(),
            delay,due,interval:INTERVAL,nesting:q.nesting.saturating_add(1),consecutive_aborts:0 });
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
        let cb = q.remove_idle(id).unwrap();
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = &mut self.js else { return false };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            let cb = cx.root(JsValue::from_obj(cb));
            let result = with_host(cx, |vm, h| {
                Ok(h.alloc(vm, HostClass::IdleDeadline, 0, vec![JsValue::number(end)]))
            }).and_then(|deadline| cx.call(cb, JsValue::UNDEFINED, &[deadline]));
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
            if timer.interval {
                let t = q.entries.get_mut(&id).unwrap();
                t.nesting = t.nesting.saturating_add(1);
                let step = if t.nesting >= 5 { t.delay.max(4) } else { t.delay };
                t.due = now.saturating_add(step);
                q.order.insert((t.due,id));
            } else { q.entries.remove(&id); }
            q.nesting = timer.nesting;
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { break };
            let result = js.with_context(Some(&mut self.host),|cx| {
                let window = JsValue::from_obj(cx.vm.global);
                cx.call(JsValue::from_obj(timer.func),window,&timer.args)
            });
            self.record_ops();
            self.host.timers.nesting = 0;
            if let Some(t) = self.host.timers.entries.get_mut(&id) {
                t.consecutive_aborts = if result == Err(JsException::BudgetExceeded) { t.consecutive_aborts+1 } else {0};
                if t.consecutive_aborts >= 3 {
                    self.host.timers.remove(id);
                    self.host.console(3,"Interval canceled after three consecutive budget aborts".into());
                }
            }
            if let Err(e) = result { self.report_error(e); }
            self.microtasks(events);
            self.after_turn(events);
            if self.document != doc { break; }
        }
    }
}
