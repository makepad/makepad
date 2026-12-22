#![forbid(unsafe_code)]
use crate::frames::FrameTask;
use crate::js_host::{accessor,arg,internal,method,prop,host_parts, with_host,HostClass,WebHost};
use crate::session::{Events,PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer,JsContext,JsException,JsValue,ObjId};
use std::cell::Cell;
use std::collections::{BTreeMap,BTreeSet,HashMap,VecDeque};
use std::rc::Rc;
use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};

#[derive(Clone)]
pub(crate) struct PageClock {
    start: Instant,
    epoch_ms: Rc<Cell<f64>>,
    nav_lead_ms: f64,
    manual: Rc<Cell<Option<Duration>>>,
    deterministic: bool,
    /// Script's reads of `manual` since it last advanced, when a spin on it was noticed, and
    /// the latest time such a spin reached.
    reads: Rc<Cell<u32>>,
    anchor: Rc<Cell<Instant>>,
    observed: Rc<Cell<Duration>>,
    anim_sample: Rc<Cell<Option<f64>>>,
    pub(crate) frame_pending: bool,
}
impl PageClock {
    pub fn new(deterministic: bool) -> Self {
        Self {
            start: Instant::now(),
            // Freeze wall time at 2024-01-01 UTC. The document clock still starts at
            // zero, which Navigation Timing reserves for an unavailable milestone.
            epoch_ms: Rc::new(Cell::new(if deterministic { 1_704_067_200_000.0 } else {
                SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1000.0
            })),
            nav_lead_ms: 0.0,
            manual: Rc::new(Cell::new(deterministic.then_some(Duration::ZERO))),
            deterministic,
            reads: Rc::new(Cell::new(0)),
            anchor: Rc::new(Cell::new(Instant::now())),
            observed: Rc::new(Cell::new(Duration::ZERO)),
            anim_sample: Rc::new(Cell::new(None)),
            frame_pending: false,
        }
    }
    /// Includes the document fetch in high-resolution timestamps from this realm.
    pub fn set_nav_lead_ms(&mut self, lead_ms: f64) {
        self.nav_lead_ms = if !self.deterministic && lead_ms.is_finite() && lead_ms > 0.0 { lead_ms } else { 0.0 };
        self.anim_sample.set(None);
    }
    pub fn time_origin_ms(&self) -> f64 { Self::coarsen(self.epoch_ms.get() - self.nav_lead_ms) }
    /// Starts this clock no earlier than `epoch_ms`, the time of the realm that made it,
    /// which a manual clock may have run ahead of the wall clock.
    pub fn start_after(&self, epoch_ms: f64) { self.epoch_ms.set(self.epoch_ms.get().max(epoch_ms)); }
    pub fn now(&self) -> f64 {
        self.nav_lead_ms + self.manual.get().unwrap_or_else(|| self.start.elapsed()).as_secs_f64() * 1000.0
    }
    /// Future page deadlines cannot expire on a frozen clock. Already-due
    /// work still needs a turn, as do independent wall-clock completions.
    pub fn schedules(&self, delay: Duration) -> bool { !self.deterministic || delay.is_zero() }
    /// The time script reads. A manual clock only steps between turns, so a script that keeps
    /// reading it is waiting for it to change: from then on it moves with real time.
    fn script_time(&self) -> f64 {
        if self.deterministic { return self.now(); }
        const SPIN_READS: u32 = 100;
        let Some(base) = self.manual.get() else { return self.now() };
        let reads = self.reads.get().saturating_add(1);
        self.reads.set(reads);
        if reads < SPIN_READS { return self.now(); }
        if reads == SPIN_READS { self.anchor.set(Instant::now()); }
        // `anchor.elapsed()` is the whole time since the spin began, so it is added to the
        // manual time and never to an earlier reading.
        let at = base.saturating_add(self.anchor.get().elapsed()).max(self.observed.get());
        self.observed.set(self.observed.get().max(at));
        self.nav_lead_ms + at.as_secs_f64() * 1000.0
    }
    /// What a new timeout counts from: never before a time script has already read.
    pub fn timer_base(&self) -> f64 {
        self.now().max(self.nav_lead_ms + self.observed.get().as_secs_f64() * 1000.0)
    }
    /// HR-Time §7 coarsened timestamp shared by `performance.now()` and `Event.timeStamp`.
    /// The 125 µs step (at least the 100 µs required without cross-origin isolation) is exact
    /// in binary, so differences never fall short of the step by rounding.
    fn coarsen(ms: f64) -> f64 { (ms * 8.0).floor() / 8.0 }
    pub fn coarsened_now(&self) -> f64 { Self::coarsen(self.script_time()) }
    /// Network completion on this clock. A manually stepped clock has no
    /// mapping from a worker's wall time between steps.
    pub(crate) fn response_end(&self, finished: Instant) -> f64 {
        if self.manual.get().is_some() { return self.coarsened_now(); }
        let at = self.nav_lead_ms + finished.saturating_duration_since(self.start).as_secs_f64() * 1000.0;
        Self::coarsen(at)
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
    /// While a visible site awaits a display frame, input, timers and decoder
    /// wakes share its previous sample. Media and timers still use `now()`.
    pub fn refresh_anim(&self) {
        if !self.frame_pending {
            self.sample_frame();
        }
    }
    pub fn sample_frame(&self) {
        self.anim_sample.set(Some(self.now()));
    }
    pub fn date_now(&self) -> f64 { self.epoch_ms.get() + (self.script_time() - self.nav_lead_ms) }
    pub fn advance(&mut self, d: Duration) {
        let base = self.manual.get().unwrap_or_else(|| self.start.elapsed());
        let next = base.max(self.observed.get()).saturating_add(d);
        self.manual.set(Some(next));
        self.reads.set(0);
        self.anim_sample.set(Some(self.nav_lead_ms + next.as_secs_f64() * 1000.0));
    }
}

#[derive(Clone)]
enum TimerAction {
    Callback(ObjId, Vec<JsValue>),
    Code(String),
}

enum PostedTask {
    PostMessage {
        target: FrameTask,
        payload: crate::structured_wire::WirePayload,
        origin: String,
        source_ctx: Option<makepad_web_dom::NodeId>,
    },
    Storage {
        target: FrameTask,
        session: bool,
        change: crate::web_apis::StorageChange,
    },
}

#[derive(Default)]
pub(crate) struct PostedMessageQueue {
    tasks: VecDeque<PostedTask>,
    active_event: Option<JsValue>,
}

impl PostedMessageQueue {
    pub(crate) fn post(&mut self, target: FrameTask, payload: crate::structured_wire::WirePayload,
        origin: String, source_ctx: Option<makepad_web_dom::NodeId>) {
        self.tasks.push_back(PostedTask::PostMessage { target, payload, origin, source_ctx });
    }
}

#[derive(Clone)]
struct Timer {
    action: TimerAction, delay: u64, due: u64, interval: bool, nesting: u32, consecutive_aborts: u8,
    /// The frame whose Window scheduled it and that frame's load then.
    task: FrameTask,
}

impl Timer {
    /// What it takes in the queue, its arguments or code included.
    fn bytes(&self) -> usize {
        use std::mem::size_of;
        size_of::<Self>() + 2 * size_of::<(u64, u32)>() + match &self.action {
            TimerAction::Callback(_, args) => args.capacity() * size_of::<JsValue>(),
            TimerAction::Code(code) => code.capacity(),
        }
    }
}

impl crate::RuntimeConfig {
    /// Whether one of the queues the host keeps for the scripts of a page (timers, frame callbacks,
    /// object URLs, timing entries) may take `bytes`. The JS heap does not count them, so each
    /// may take an eighth of what that may: pages queue thousands of small things at once.
    pub(crate) fn queue_holds(&self, bytes: usize) -> bool { bytes <= self.max_js_heap_bytes / 8 }
}

/// The host's existing timer slot owns both task sources. Only timers have
/// deadlines, script-visible IDs or nesting.
pub(crate) type TimerQueue = TaskQueues;

#[derive(Default)]
pub(crate) struct TaskQueues {
    pub(crate) posted: PostedMessageQueue,
    deadlines: Timers,
}

#[derive(Default)]
struct Timers {
    entries: HashMap<u32,Timer>,
    /// `Timer::bytes` of all `entries`.
    bytes: usize,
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
    task: FrameTask,
}

impl TaskQueues {
    pub(crate) fn resume_after(&mut self, elapsed_ms: u64) {
        let q = &mut self.deadlines;
        q.order.clear();
        for (&id, timer) in &mut q.entries {
            timer.due = timer.due.saturating_add(elapsed_ms);
            q.order.insert((timer.due, id));
        }
        q.idle_timeouts.clear();
        for (&id, idle) in &mut q.idle {
            if let Some(at) = &mut idle.timeout_at {
                *at = at.saturating_add(elapsed_ms);
                q.idle_timeouts.insert((*at, id));
            }
        }
    }

    /// How long until something is due, rounded up: a clock moved on by it has reached the timer.
    pub fn next_wakeup(&self, now: f64) -> Option<Duration> {
        if !self.posted.tasks.is_empty() || !self.deadlines.idle.is_empty() { return Some(Duration::ZERO); }
        self.deadlines.order.first().map(|(due,_)| Duration::from_nanos(((*due as f64-now).max(0.0)*1e6).ceil() as u64))
    }
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(ev) = self.posted.active_event { tr.mark_value(ev); }
        for idle in self.deadlines.idle.values() { tr.mark_obj(idle.callback); }
        for t in self.deadlines.entries.values() {
            match &t.action {
                TimerAction::Callback(func, args) => {
                    tr.mark_obj(*func);
                    for &v in args { tr.mark_value(v); }
                }
                TimerAction::Code(_) => {}
            }
        }
    }
    pub(crate) fn schedule_storage_event(&mut self, target: FrameTask, session: bool, change: crate::web_apis::StorageChange) {
        self.posted.tasks.push_back(PostedTask::Storage { target, session, change });
    }
    pub(crate) fn retain_tasks(&mut self, live: impl Fn(FrameTask) -> bool) {
        self.posted.tasks.retain(|task| match task {
            PostedTask::PostMessage { target, .. } | PostedTask::Storage { target, .. } => live(*target),
        });
        self.deadlines.retain_tasks(live);
    }
}

impl Timers {
    fn insert(&mut self, id: u32, timer: Timer) {
        self.bytes += timer.bytes();
        self.order.insert((timer.due, id));
        self.entries.insert(id, timer);
    }
    fn remove(&mut self, id: u32) -> Option<Timer> {
        let t = self.entries.remove(&id)?;
        self.bytes -= t.bytes();
        self.order.remove(&(t.due, id));
        Some(t)
    }
    /// Forgets the callbacks of the tasks that are no longer `live`.
    pub(crate) fn retain_tasks(&mut self, live: impl Fn(FrameTask) -> bool) {
        let gone: Vec<u32> = self.entries.iter().filter(|(_, t)| !live(t.task)).map(|(&id, _)| id).collect();
        for id in gone { self.remove(id); }
        let gone: Vec<u32> = self.idle.iter().filter(|(_, i)| !live(i.task)).map(|(&id, _)| id).collect();
        for id in gone { self.remove_idle(id); }
    }
    fn remove_idle(&mut self, id: u32) -> Option<IdleCallback> {
        let idle = self.idle.remove(&id)?;
        if let Some(due) = idle.timeout_at { self.idle_timeouts.remove(&(due, id)); }
        Some(idle)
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
    method(vm,global,"cancelIdleCallback",1,|cx, t, a| {
        let task = timer_owner(cx, t)?;
        crate::dom_bindings::require_args(cx, a, 1)?;
        let id = cx.to_uint32(a[0])?;
        let (_, h) = host_parts(cx)?;
        let q = &mut h.timers.deadlines;
        if q.idle.get(&id).is_some_and(|cb| cb.task == task) { q.remove_idle(id); }
        Ok(JsValue::UNDEFINED)
    });
    let proto = h.bootstrap_root_proto("IdleDeadline");
    accessor(vm, proto, "didTimeout", Some(|cx, t, _| idle_deadline(cx, t, true)), None);
    method(vm, proto, "timeRemaining", 0, |cx, t, _| idle_deadline(cx, t, false));
    // queueMicrotask and Promise jobs already share the engine's FIFO queue.
}
fn request_idle(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    // A foreign window cannot schedule work in its document. FrameTask resolves
    // such a request to the running realm's idle queue.
    let t = JsValue::from_obj(crate::window_attributes::receiver(cx, t, false)?);
    let callback = arg(a, 0);
    if !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("Expected an idle callback")); }
    let options = arg(a, 1);
    let timeout = if options.is_nullish() { 0 } else {
        if !options.is_object() { return Err(cx.vm.type_error("Expected IdleRequestOptions")); }
        let timeout = prop(cx, options, "timeout")?;
        cx.to_uint32(timeout)?
    };
    let (vm, h) = host_parts(cx)?;
    let q = &mut h.timers.deadlines;
    if !h.config.queue_holds((q.idle.len() + 1) * 2 * std::mem::size_of::<IdleCallback>()) {
        return Err(vm.range_error("Too many idle callbacks"));
    }
    loop {
        q.next_idle = q.next_idle.wrapping_add(1).max(1);
        if !q.idle.contains_key(&q.next_idle) { break; }
    }
    let id = q.next_idle;
    let timeout_at = (timeout > 0).then(|| (h.clock.now() + f64::from(timeout)).ceil() as u64);
    let task = FrameTask::of_receiver(vm, h, t);
    let q = &mut h.timers.deadlines;
    if let Some(due) = timeout_at { q.idle_timeouts.insert((due, id)); }
    q.idle.insert(id, IdleCallback { callback: callback.as_obj().unwrap(), timeout_at, task });
    Ok(JsValue::number(f64::from(id)))
}

fn idle_deadline(cx: &mut JsContext, receiver: JsValue, did_timeout: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    h.receiver_id(vm, receiver, HostClass::IdleDeadline)?;
    let end = internal(vm, receiver, 0).as_number().unwrap();
    Ok(if did_timeout { JsValue::from_bool(end < 0.) }
       else { JsValue::number((end - h.clock.now()).max(0.)) })
}
fn timer_owner(cx: &mut JsContext, t: JsValue) -> JsResult<FrameTask> {
    let (vm, h) = host_parts(cx)?;
    let (frame, _) = crate::frame_proxy::require_same_origin_window(vm, h, t)?;
    Ok(FrameTask::of(h, frame))
}

fn schedule<const INTERVAL: bool>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let task = timer_owner(cx, t)?;
    crate::dom_bindings::require_args(cx, a, 1)?;
    let cb = arg(a,0);
    let action = if cx.vm.is_callable(cb) {
        TimerAction::Callback(cb.as_obj().unwrap(), a.get(2..).unwrap_or_default().to_vec())
    } else {
        let code = crate::trusted_types_js::verify_script(cx, cb, if INTERVAL { "Window setInterval" } else { "Window setTimeout" })?;
        // Code the policies refuse makes no timer.
        if code.is_empty() { return Ok(JsValue::number(0.)); }
        TimerAction::Code(code)
    };
    let delay = cx.to_integer(arg(a,1))?.clamp(0.0, f64::from(i32::MAX)) as u64;
    let (vm, h) = host_parts(cx)?;
    let q = &mut h.timers.deadlines;
    let delay = if q.nesting >= 5 { delay.max(4) } else { delay };
    let due = (h.clock.timer_base() as u64).saturating_add(delay);
    loop {
        q.next_id = q.next_id.wrapping_add(1).max(1);
        if !q.entries.contains_key(&q.next_id) {break;}
    }
    let id = q.next_id;
    let timer = Timer { action, delay, due, interval:INTERVAL, nesting:q.nesting.saturating_add(1), consecutive_aborts:0, task };
    if !h.config.queue_holds(q.bytes + timer.bytes()) { return Err(vm.range_error("Too many timers")); }
    q.insert(id, timer);
    Ok(JsValue::number(f64::from(id)))
}
fn cancel(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let task = timer_owner(cx, t)?;
    let id = cx.to_uint32(arg(a,0))?;
    let (_, h) = host_parts(cx)?;
    let q = &mut h.timers.deadlines;
    if q.entries.get(&id).is_some_and(|timer| timer.task == task) { q.remove(id); }
    Ok(JsValue::UNDEFINED)
}
impl PageSession {
    /// One idle task per event loop turn. An expired timeout can run even
    /// when a timer is due; otherwise yield to scheduled work and the next frame.
    pub(crate) fn run_idle_callback(&mut self, events: &mut Events) -> bool {
        if self.host.timers.deadlines.idle.is_empty() { return false; }
        let now = self.host.clock.now();
        let frame_pending = self.has_pending_raf();
        // An idle period starts only once the tasks page script queued have run.
        let queued = !self.host.timers.posted.tasks.is_empty() || self.wiz_has_pending_work();
        let q = &mut self.host.timers.deadlines;
        let expired = q.idle_timeouts.first().filter(|(at, _)| *at as f64 <= now);
        let (id, end) = if let Some(&(_, id)) = expired { (id, -1.) } else {
            if queued { return false; }
            // Idle periods last at most 50 ms, or one refresh when frames are pending.
            let mut end = now + if frame_pending { 1000. / 60. } else { 50. };
            if let Some(&(timer, _)) = q.order.first() { end = end.min(timer as f64); }
            if end <= now { return false; }
            (*q.idle.first_key_value().unwrap().0, end)
        };
        let idle = q.remove_idle(id).unwrap();
        // A callback of a frame whose document is gone never runs.
        if !self.host.frame_task_live(idle.task) { return false; }
        if !self.invoke_callback(|cx| {
            let cb = cx.root(JsValue::from_obj(idle.callback));
            with_host(cx, |vm, h| {
                Ok(h.alloc(vm, HostClass::IdleDeadline, 0, vec![JsValue::number(end)]))
            }).and_then(|deadline| crate::frames::with_frame(cx, idle.task.frame.map(Some), |cx| cx.call(cb, JsValue::UNDEFINED, &[deadline])))
        }) { return false; }
        self.microtasks_in(idle.task.frame, events);
        true
    }

    /// Give posted tasks their own turn budget so a queue of due timers cannot
    /// starve message delivery and a stream of messages still yields to timers.
    fn run_posted_messages(&mut self, events: &mut Events) {
        const MAX_POSTED_PER_POLL: usize = 64;
        let doc = self.document;
        for _ in 0..MAX_POSTED_PER_POLL {
            let Some(task) = self.host.timers.posted.tasks.pop_front() else { break };
            self.host.clock.refresh_anim();
            self.set_fuel(self.config.turn_ops_budget);
            match task {
                PostedTask::PostMessage { target, payload, origin, source_ctx } => {
                    if !self.host.frame_task_live(target) { continue; }
                    self.deliver_post_message(target.frame, payload, &origin, source_ctx, false, events);
                }
                PostedTask::Storage { target, session, change } => {
                    if !self.host.frame_task_live(target) { continue; }
                    self.deliver_storage_event(target.frame, session, &change, events);
                }
            }
            self.after_turn(events);
            if self.document != doc || self.pending.is_some() { break; }
        }
    }

    pub(crate) fn run_timers(&mut self, events: &mut Events) {
        const MAX_TIMERS_PER_POLL: usize = 32;
        if self.pending.is_some() { return; }
        let doc = self.document;
        self.run_posted_messages(events);
        if self.document != doc || self.pending.is_some() { return; }
        for _ in 0..MAX_TIMERS_PER_POLL {
            let now = self.host.clock.now() as u64;
            let q = &mut self.host.timers.deadlines;
            let Some(&(due,id)) = q.order.first() else { break };
            if due > now { break; }
            let timer = if q.entries[&id].interval { q.entries[&id].clone() } else { q.remove(id).unwrap() };
            // A timer of a frame whose document is gone is dropped, so no dead interval spins.
            if !self.host.frame_task_live(timer.task) {
                self.host.timers.deadlines.remove(id);
                self.host.timers.deadlines.nesting = 0;
                continue;
            }
            let q = &mut self.host.timers.deadlines;
            if timer.interval {
                let t = q.entries.get_mut(&id).unwrap();
                t.nesting = t.nesting.saturating_add(1);
                let step = if t.nesting >= 5 { t.delay.max(4) } else { t.delay };
                t.due = now.saturating_add(step);
                q.order.remove(&(due,id));
                q.order.insert((t.due,id));
            }
            q.nesting = timer.nesting;
            self.host.clock.refresh_anim();
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { break };
            let url = self.url.clone();
            let frame = timer.task.frame;
            let result = match &timer.action {
                // A frame's callback runs with that frame's Window as the global and `this`.
                TimerAction::Callback(func, args) => js.with_context(Some(&mut self.host),|cx| {
                    crate::frames::with_frame(cx, frame.map(Some), |cx| {
                        let window = with_host(cx, |vm, h| Ok(crate::frames::callback_window(vm, h, frame, *func)))?;
                        cx.call(JsValue::from_obj(*func), JsValue::from_obj(window), args)
                    })
                }).map(|_| ()),
                TimerAction::Code(code) => match frame {
                    Some(f) => {
                        let frame_url = self.host.frames.by_iframe.get(&f).map_or_else(String::new, |st| st.url.to_string());
                        js.with_context(Some(&mut self.host), |cx| crate::frames::eval_in_frame(cx, f, code, &frame_url))
                    }
                    None => js.eval_with_host(code, &url, &mut self.host).map(|_| ()),
                },
            };
            self.record_ops();
            self.host.timers.deadlines.nesting = 0;
            if let Some(t) = self.host.timers.deadlines.entries.get_mut(&id) {
                t.consecutive_aborts = if result == Err(JsException::BudgetExceeded) { t.consecutive_aborts+1 } else {0};
                if t.consecutive_aborts >= 3 {
                    self.host.timers.deadlines.remove(id);
                    self.host.console(3,"Interval canceled after three consecutive budget aborts".into());
                }
            }
            if let Err(e) = result { self.report_script_error(e, &url, 1, 1); }
            self.microtasks_in(frame, events);
            self.after_turn(events);
            if self.document != doc || self.pending.is_some() { break; }
        }
    }

    /// Fires a queued `storage` event at a window that shares the changed area.
    fn deliver_storage_event(&mut self, target_ctx: Option<makepad_web_dom::NodeId>, session: bool,
        change: &crate::web_apis::StorageChange, events: &mut Events) {
        let Some(js) = &mut self.js else { return };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let target = with_host(cx, |vm, h| {
                let Some(doc) = crate::frame_proxy::context_doc(h, target_ctx) else { return Ok(None) };
                if !h.is_active_doc(doc) { return Ok(None); }
                // A frame may have navigated since the storage area selected its recipients.
                // Inherited URLs such as about:srcdoc have no tuple origin of their own.
                if let Ok(url) = makepad_web_net::Url::parse(&change.url) {
                    let origin = url.origin();
                    if matches!(origin, makepad_web_net::Origin::Tuple { .. }) && !origin.same_origin(&h.document_origin(doc)) {
                        return Ok(None);
                    }
                }
                let Some(window) = crate::frame_proxy::context_window(vm, h, target_ctx) else { return Ok(None) };
                Ok(Some((window, crate::frames::switch_frame(vm, h, target_ctx))))
            })?;
            let Some((window, previous)) = target else { return Ok(()) };
            let mark = cx.root_mark();
            let area = with_host(cx, |vm, h| Ok(crate::window_attributes::value(vm, h, window,
                if session { "sessionStorage" } else { "localStorage" }).unwrap_or(JsValue::NULL)));
            let result = area.and_then(|area| {
                cx.root(area);
                let event = with_host(cx, |vm, h| {
                    let (_, event) = h.new_event(vm, "StorageEvent",
                        crate::events_js::LiveEvent::new("storage", false, false, JsValue::NULL));
                    let object = event.as_obj().unwrap();
                    vm.temp_roots.push(event);
                    for (name, text) in [("key", &change.key), ("oldValue", &change.old), ("newValue", &change.new)] {
                        let value = text.as_deref().map_or(JsValue::NULL, |text| vm.new_string(text));
                        crate::js_host::field(vm, object, name, value);
                    }
                    let url = vm.new_string(&change.url);
                    crate::js_host::field(vm, object, "url", url);
                    crate::js_host::field(vm, object, "storageArea", area);
                    vm.temp_roots.pop();
                    Ok(event)
                })?;
                cx.root(event);
                crate::events_js::dispatch(cx, JsValue::from_obj(window), event).map(|_| ())
            });
            cx.root_reset(mark);
            let _ = with_host(cx, |vm, h| { crate::frames::switch_frame(vm, h, previous); Ok(()) });
            result
        });
        self.record_ops();
        if let Err(error) = result { self.report_error(error); }
        self.microtasks_in(target_ctx, events);
    }

    /// Delivers a queued `window.postMessage` task, deserializing the payload inside the
    /// target window's realm (`"messageerror"` when it cannot be) and performing a microtask
    /// checkpoint after each listener (HTML §8.1.7.3 clean up after running a callback).
    pub(crate) fn deliver_post_message(
        &mut self,
        target_ctx: Option<makepad_web_dom::NodeId>,
        payload: crate::structured_wire::WirePayload,
        origin_str: &str,
        source_ctx: Option<makepad_web_dom::NodeId>,
        from_remote_parent: bool,
        events: &mut Events,
    ) {
        use crate::events_js::LiveEvent;
        use crate::js_host::field;
        use makepad_web_dom::EventPhase;
        let doc = self.document;
        let Some(js) = &mut self.js else { return };
        let setup = js.with_context(Some(&mut self.host), |cx| {
            let active = with_host(cx, |vm, h| {
                if let Some(f) = target_ctx {
                    if !h.frames.by_iframe.get(&f).is_some_and(|st| st.active) {
                        return Ok(None);
                    }
                }
                let Some(win) = crate::frame_proxy::context_window(vm, h, target_ctx) else {
                    return Ok(None);
                };
                Ok(Some((win, crate::frames::switch_frame(vm, h, target_ctx))))
            })?;
            let Some((target_win, prev)) = active else { return Ok(None) };
            let mark = cx.root_mark();
            let res = (|| {
                let (kind, data, ports) = crate::structured_wire::deserialize_message(cx, payload)?;
                let (vm, h) = host_parts(cx)?;
                let (eid, ev) = h.new_event(vm, "MessageEvent", LiveEvent::new(kind, false, false, JsValue::NULL));
                let obj = ev.as_obj().unwrap();
                field(vm, obj, "data", data);
                let origin = vm.new_string(origin_str);
                field(vm, obj, "origin", origin);
                let empty = vm.new_string("");
                field(vm, obj, "lastEventId", empty);
                let source_val = if from_remote_parent { h.frames.popup_source.or(h.frames.remote_parent) }
                    else if crate::frame_proxy::context_doc(h, source_ctx).is_none() { None }
                    else { crate::frame_proxy::window_ref_for(vm, h, source_ctx, target_ctx) }
                    .map_or(JsValue::NULL, JsValue::from_obj);
                field(vm, obj, "source", source_val);
                let ports = crate::messaging_js::frozen_ports(vm, &ports);
                field(vm, obj, "ports", ports);
                let ids = h.events.window_listener_ids(target_ctx, kind);
                let live = h.live_events.get_mut(&eid).unwrap();
                live.dispatching = true;
                live.target = JsValue::from_obj(target_win);
                live.event.phase = EventPhase::AtTarget;
                live.has_window = true;
                h.event_dispatch_depth += 1;
                h.timers.posted.active_event = Some(ev);
                Ok(Some((eid, ev, ids, target_win)))
            })();
            cx.root_reset(mark);
            let _ = with_host(cx, |vm, h| { crate::frames::switch_frame(vm, h, prev); Ok(()) });
            res
        });
        let Ok(Some((eid, ev, ids, target_win))) = setup else { return };
        let target_val = JsValue::from_obj(target_win);
        for id in ids {
            if self.document != doc { break; }
            if self.host.live_events.get(&eid).is_none_or(|e| e.stop_immediate) { break; }
            // The listener runs in the realm of the window the message was posted to.
            if !self.invoke_callback(|cx| crate::frames::with_frame(cx, Some(target_ctx), |cx| {
                crate::events_js::invoke(cx, id, ev, eid, target_val, false)
            })) { break; }
            self.microtasks_in(target_ctx, events);
        }
        if self.document == doc {
            if let Some(e) = self.host.live_events.get_mut(&eid) {
                e.finish_dispatch();
                e.target = target_val;
            }
            self.host.event_dispatch_depth = self.host.event_dispatch_depth.saturating_sub(1);
            self.host.timers.posted.active_event = None;
        }
    }
}

#[test]
fn posted_tasks_have_no_timer_ids_and_run_with_a_full_timer_queue() {
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};
    let config = crate::RuntimeConfig { max_js_heap_bytes: 16 << 20, ..Default::default() };
    let mut page = PageSession::with_transport(Size::new(1., 1.), config, makepad_web_net::MockTransport::default());
    let url = "https://app.example/";
    page.handle_command(PageCommand::LoadHtml { base_url: url.into(), html: String::new() }, &mut FixedTextMeasurer);
    let js = page.js.as_mut().unwrap();
    js.eval_with_host(r#"
        var heard = [], fired = 0, rejected = 0;
        onmessage = e => heard.push(Object.isFrozen(e.ports) && e.data);
        onstorage = e => heard.push(e.key);
        try { postMessage('bad', '*', null) } catch (e) { if (e instanceof TypeError) rejected++ }
        try { postMessage('bad', { transfer: null }) } catch (e) { if (e instanceof TypeError) rejected++ }
        postMessage('first', '*');
        clearTimeout(1);
        for (let i = 0; i < 33; i++) setTimeout(() => fired++, 0);
        const late = () => {};
        try { for (;;) setTimeout(late, 1e6) } catch (e) { if (e instanceof RangeError) rejected++ }
    "#, url, &mut page.host).unwrap();
    page.host.timers.schedule_storage_event(FrameTask::root(&page.host), false, crate::web_apis::StorageChange {
        key: Some("middle".into()), old: None, new: Some("value".into()), url: url.into(),
    });
    js.eval_with_host("postMessage('last', '*')", url, &mut page.host).unwrap();
    page.poll(&mut FixedTextMeasurer);
    let check = "rejected === 3 && heard.join() === 'first,middle,last' && fired === 32";
    assert_eq!(page.js.as_mut().unwrap().eval_with_host(check, url, &mut page.host).unwrap().as_bool(), Some(true));
    assert_eq!(page.next_wakeup(), Some(Duration::ZERO));
    page.poll(&mut FixedTextMeasurer);
    // What has fired leaves room for others.
    let check = "fired === 33 && setTimeout(late, 1e6) > 0";
    assert_eq!(page.js.as_mut().unwrap().eval_with_host(check, url, &mut page.host).unwrap().as_bool(), Some(true));
}
