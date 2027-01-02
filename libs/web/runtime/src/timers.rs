#![forbid(unsafe_code)]
use crate::frames::FrameTask;
use crate::modules_js::DeferItem;
use crate::js_host::{accessor,arg,internal,method,prop,host_parts, with_host,HostClass,WebHost};
use crate::session::{Events,PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_web_dom::NodeId;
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
    /// A manual clock has no mapping from a worker's wall time between steps.
    pub(crate) fn network_time(&self, instant: Instant) -> Option<f64> {
        if self.manual.get().is_some() { return None; }
        let at = self.nav_lead_ms + instant.saturating_duration_since(self.start).as_secs_f64() * 1000.0;
        Some(Self::coarsen(at))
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
    /// Whether the host moves this clock itself, so that real time says nothing about the page.
    fn is_stepped(&self) -> bool { self.manual.get().is_some() }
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
    FrameNavigate(FrameTask),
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
    pub(crate) fn navigate(&mut self, target: FrameTask) {
        self.tasks.push_back(PostedTask::FrameNavigate(target));
    }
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
    /// What this turn has run so far: [`PageSession::begin_task_slice`].
    slice: TaskSlice,
    /// The script queues that stopped at the end of a slice, in the order they go on in.
    yielded: Vec<ScriptQueue>,
    /// The one of them that has its turn now.
    turn: Option<ScriptQueue>,
    /// The scripts in no order that can run, as they became ready.
    pub(crate) async_ready: VecDeque<AsyncScript>,
    /// The document was told that a budget abort dropped its promise jobs.
    pub(crate) dropped_jobs_told: bool,
}

/// How long the task sources of one turn (messages, broadcasts, timers, scripts in order) run
/// together before input, commands and frames get their chance: a frame's time while one is
/// due, two otherwise. Each source runs one task a turn however long the others took.
const FRAME_SLICE: Duration = Duration::from_millis(16);
const IDLE_SLICE: Duration = Duration::from_millis(32);

/// The slice of one turn, however often its task sources are entered.
#[derive(Default)]
struct TaskSlice {
    /// When the first source began to run script.
    began: Option<Instant>,
    /// It was used up, and stays so for the turn: a frame no longer due does not lengthen it.
    spent: bool,
    /// A script ran. The parser's, the deferred, the ordered and the async ones, modules and
    /// those of frames included, are one source.
    script_ran: bool,
}

/// The queues of scripts. One that a slice was too short for goes on in a later turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScriptQueue {
    /// The parser, then the deferred scripts.
    Document,
    /// Those that script inserted with `async = false`.
    Ordered,
    /// `TaskQueues::async_ready`.
    Async,
    /// The parser of a frame's document, then its deferred scripts.
    Frame { iframe: NodeId, load_id: u64 },
}

/// A script that runs once it is there, whatever others wait for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AsyncScript {
    /// An `async` classic script of the page, by its id.
    Classic(u64),
    /// An `async` classic script of a frame's document.
    Frame { iframe: NodeId, load_id: u64, script_id: u64 },
    /// A module graph that is no script in order: an `async` one or a dynamic import.
    Module(u64),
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
        if !self.yielded.is_empty() || !self.posted.tasks.is_empty() || !self.deadlines.idle.is_empty() { return Some(Duration::ZERO); }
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
            PostedTask::FrameNavigate(target) | PostedTask::PostMessage { target, .. } | PostedTask::Storage { target, .. } => live(*target),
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
    method(vm,global,"clearTimeout",0,cancel);
    method(vm,global,"clearInterval",0,cancel);
    if h.config.worker_scope.is_some() || h.config.wire_profile == crate::WireProfile::SafariMacOs { return; }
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
        let sink = match (host_parts(cx)?.1.config.worker_scope.is_some(), INTERVAL) {
            (true, true) => "WorkerGlobalScope setInterval",
            (true, false) => "WorkerGlobalScope setTimeout",
            (false, true) => "Window setInterval",
            (false, false) => "Window setTimeout",
        };
        let code = crate::trusted_types_js::verify_script(cx, cb, sink)?;
        // Code the policies refuse makes no timer.
        if code.is_empty() { return Ok(JsValue::number(0.)); }
        TimerAction::Code(code)
    };
    // Web IDL converts the delay to a signed long before HTML clamps negative delays.
    let delay = cx.to_int32(arg(a,1))?.max(0) as u64;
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
    /// Whether the task sources of this turn have used up its slice; the first to ask begins it.
    /// Only a host that is woken has other work waiting in between: one that polls, or steps the
    /// page's clock, gets the same tasks per turn however fast the machine is.
    pub(crate) fn task_slice_spent(&mut self) -> bool {
        if self.config.wake.is_none() || self.host.clock.is_stepped() { return false; }
        if self.host.timers.slice.spent { return true; }
        let began = *self.host.timers.slice.began.get_or_insert_with(Instant::now);
        let frame_due = !self.host.raf_queue.is_empty() || self.host.dirty.style || self.host.dirty.layout_pending();
        let length = if frame_due && !self.host.is_hidden(self.host.page.doc) { FRAME_SLICE } else { IDLE_SLICE };
        self.host.timers.slice.spent = began.elapsed() >= length;
        self.host.timers.slice.spent
    }

    /// A turn or a command begins: nothing of an earlier one, or of the idle time since, counts.
    pub(crate) fn begin_task_slice(&mut self) {
        self.host.timers.slice = TaskSlice::default();
        self.host.timers.turn = None;
    }

    /// A script is about to run, whatever is left of the slice.
    pub(crate) fn note_script(&mut self) {
        self.task_slice_spent();
        self.host.timers.slice.script_ran = true;
    }

    /// Whether the slice is used up and a script had its go in it: another one waits
    /// for the next turn, wherever in this one it became ready.
    pub(crate) fn scripts_spent(&mut self) -> bool { self.host.timers.slice.script_ran && self.task_slice_spent() }

    /// Leaves `queue` to the next turn, which is due at once.
    pub(crate) fn yield_scripts(&mut self, queue: ScriptQueue) {
        let yielded = &mut self.host.timers.yielded;
        if !yielded.contains(&queue) { yielded.push(queue); }
    }

    /// Whether `queue` has to wait, which leaves it to its next turn: the slice is used up, or
    /// other queues wait already, which it goes behind however its scripts became ready.
    pub(crate) fn script_waits(&mut self, queue: ScriptQueue) -> bool {
        let timers = &self.host.timers;
        let behind = !timers.yielded.is_empty() && timers.turn != Some(queue);
        let waits = behind || self.scripts_spent();
        if waits { self.yield_scripts(queue); }
        waits
    }

    /// Whether the next script of `queue`, which is ready, runs now. Else it yields.
    pub(crate) fn takes_script(&mut self, queue: ScriptQueue) -> bool {
        if self.script_waits(queue) { return false; }
        self.note_script();
        true
    }

    /// Runs `script`, which is ready, now or in a later turn.
    pub(crate) fn run_async_script(&mut self, script: AsyncScript, events: &mut Events) {
        self.host.timers.async_ready.push_back(script);
        self.drain_async(events);
    }

    fn drain_async(&mut self, events: &mut Events) {
        let doc = self.document;
        while self.document == doc && !self.host.timers.async_ready.is_empty() && self.takes_script(ScriptQueue::Async) {
            match self.host.timers.async_ready.pop_front() {
                Some(AsyncScript::Classic(id)) => if let Some(n) = self.host.page.async_scripts.remove(&id) { self.external_ready(id, n, events); },
                Some(AsyncScript::Frame { iframe, load_id, script_id }) => self.run_async_frame_script(iframe, load_id, script_id, events),
                Some(AsyncScript::Module(graph)) => self.run_graph(graph, events),
                None => {}
            }
            // The next one waits until it is known whether the page goes.
            if self.document == doc && self.pending.is_some() && !self.host.timers.async_ready.is_empty() {
                self.yield_scripts(ScriptQueue::Async);
                break;
            }
        }
    }

    /// What was left to a later turn is dropped with the page's scripts it was for.
    pub(crate) fn forget_yielded_scripts(&mut self) {
        let timers = &mut self.host.timers;
        timers.async_ready.retain(|script| !matches!(script, AsyncScript::Classic(_)));
        let others = !timers.async_ready.is_empty();
        timers.yielded.retain(|queue| matches!(queue, ScriptQueue::Frame { .. }) || *queue == ScriptQueue::Async && others);
    }

    /// A navigation that never came leaves the page to go on. It canceled the page's requests:
    /// scripts that were still on their way have failed, and those behind them get their turn.
    pub(crate) fn go_on_with_scripts(&mut self) {
        self.go_on_with_frames();
        let page = &mut self.host.page;
        let timers = &mut self.host.timers;
        let failed = || Err("The request was canceled by a navigation".to_owned());
        let mut late: Vec<u64> = page.async_scripts.keys().copied().filter(|id| !page.script_sources.contains_key(id)).collect();
        late.sort_unstable();
        timers.async_ready.extend(late.iter().map(|&id| AsyncScript::Classic(id)));
        let ordered = page.ordered_scripts.iter().chain(&page.defer_queue).filter_map(|item| match item {
            DeferItem::Classic { script_id, .. } => Some(*script_id),
            DeferItem::Module { .. } => None,
        });
        for id in late.into_iter().chain(ordered).chain(page.parser_blocked_on) {
            page.script_sources.entry(id).or_insert_with(failed);
        }
        let document = page.parser.is_some() || page.parser_blocked_on.is_some() || !page.defer_queue.is_empty();
        for (queue, waits) in [(ScriptQueue::Document, document), (ScriptQueue::Ordered, !page.ordered_scripts.is_empty()),
            (ScriptQueue::Async, !timers.async_ready.is_empty())] {
            if waits && !timers.yielded.contains(&queue) { timers.yielded.push(queue); }
        }
    }

    /// Whether an `async` script of the page is there but has not run: `load` waits for it.
    pub(crate) fn async_script_waits(&self) -> bool {
        self.host.timers.async_ready.iter().any(|script| matches!(script, AsyncScript::Classic(_)))
    }

    /// Goes on with the script queues earlier slices left. One that yields again goes behind
    /// the others, so a long parse and a chain of ordered scripts take turns.
    fn resume_yielded_scripts(&mut self, events: &mut Events) {
        let doc = self.document;
        for _ in 0..self.host.timers.yielded.len() {
            if self.host.timers.yielded.is_empty() || self.scripts_spent() { return; }
            let queue = self.host.timers.yielded.remove(0);
            self.host.timers.turn = Some(queue);
            match queue {
                ScriptQueue::Document => {
                    self.resume_document(events);
                    if self.document == doc && self.pending.is_none() && !self.host.timers.yielded.contains(&queue) { self.drain_defer(events); }
                }
                ScriptQueue::Ordered => self.drain_ordered(events),
                ScriptQueue::Async => self.drain_async(events),
                ScriptQueue::Frame { iframe, load_id } => self.resume_frame(iframe, load_id, events),
            }
            self.host.timers.turn = None;
            if self.document != doc || self.pending.is_some() { return; }
        }
    }

    /// Goes on with the page's parser, first with the script that it stopped for if that can run.
    fn resume_document(&mut self, events: &mut Events) {
        if self.host.page.style_blocked.is_some() {
            if !self.script_blocking_sheet_pending() { self.resume_style_blocked(events); }
            return;
        }
        match self.host.page.parser_blocked_on.filter(|id| self.host.page.script_sources.contains_key(id)) {
            Some(id) => self.finish_parser_blocking_script(id, events),
            None => self.resume_parser(events),
        }
    }

    /// One idle task per event loop turn. An expired timeout can run even
    /// when a timer is due; otherwise yield to scheduled work and the next frame.
    pub(crate) fn run_idle_callback(&mut self, events: &mut Events) -> bool {
        if self.host.timers.deadlines.idle.is_empty() { return false; }
        let now = self.host.clock.now();
        let frame_pending = self.has_pending_raf();
        // An idle period starts only once the tasks page script queued have run.
        let queued = !self.host.timers.yielded.is_empty() || !self.host.timers.posted.tasks.is_empty() || self.wiz_has_pending_work();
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
    /// starve message delivery and a stream of messages still yields to timers. A `cohort` is
    /// that many tasks from the front of the queue, all of which run now.
    fn run_posted_messages(&mut self, cohort: Option<usize>, events: &mut Events) {
        const MAX_POSTED_PER_POLL: usize = 64;
        let doc = self.document;
        // A message's checkpoint runs its microtasks, then the posted task
        // source keeps its turn. Pick up DOM manipulation tasks after the slice.
        let deferred = std::mem::replace(&mut self.host.events.defer_dom_tasks, true);
        for _ in 0..cohort.unwrap_or(MAX_POSTED_PER_POLL) {
            let Some(task) = self.host.timers.posted.tasks.pop_front() else { break };
            self.host.clock.refresh_anim();
            self.set_fuel(self.config.turn_ops_budget);
            match task {
                PostedTask::FrameNavigate(target) => {
                    let Some(frame) = target.frame.filter(|_| self.host.frame_task_live(target)) else { continue };
                    self.host.actions.push(crate::js_host::HostAction::FrameNavigate(frame));
                }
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
            if self.document != doc || self.pending.is_some() || self.task_slice_spent() && cohort.is_none() { break; }
        }
        if self.document == doc {
            self.host.events.defer_dom_tasks = deferred;
            if !deferred && !self.host.page.dom_tasks.is_empty() { self.microtasks(events); }
        }
    }

    /// The last task sources of a turn: scripts left by the slice before, posted messages, timers.
    pub(crate) fn run_timers(&mut self, events: &mut Events) {
        if self.pending.is_some() { return; }
        let doc = self.document;
        self.resume_yielded_scripts(events);
        if self.document != doc || self.pending.is_some() { return; }
        // Begins the slice for a turn whose other sources had nothing to run.
        self.task_slice_spent();
        self.run_posted_messages(None, events);
        if self.document != doc || self.pending.is_some() { return; }
        self.run_due_timers(events);
    }

    /// What the page posted before a frame's next document came finds the one it came from. All
    /// of it runs, past the slice too, as the document is installed right after; what these tasks
    /// post in turn is not waited for. Scripts in order keep to their own time.
    pub(crate) fn run_tasks_before_frame_document(&mut self, events: &mut Events) {
        if self.pending.is_some() { return; }
        let doc = self.document;
        self.task_slice_spent();
        self.run_posted_messages(Some(self.host.timers.posted.tasks.len()), events);
        if self.document != doc || self.pending.is_some() { return; }
        self.run_due_timers(events);
    }

    fn run_due_timers(&mut self, events: &mut Events) {
        const MAX_TIMERS_PER_POLL: usize = 32;
        let doc = self.document;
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
                        crate::events_extra::call_and_report(cx, JsValue::from_obj(*func), JsValue::from_obj(window), args)
                    })
                }),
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
            if self.document != doc || self.pending.is_some() || self.task_slice_spent() { break; }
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
        use crate::events_js::MessageFields;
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
                let source_val = if from_remote_parent { h.frames.popup_source.or(h.frames.remote_parent) }
                    else if crate::frame_proxy::context_doc(h, source_ctx).is_none() { None }
                    else { crate::frame_proxy::window_ref_for(vm, h, source_ctx, target_ctx) }
                    .map_or(JsValue::NULL, JsValue::from_obj);
                let fields = MessageFields::received(vm, data, origin_str, source_val, &ports);
                let (eid, ev) = h.new_message_event(vm, kind, fields);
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

/// A page whose host is woken for work, as a browser's is, and so runs its tasks in slices.
#[cfg(test)]
fn sliced_page(transport: impl makepad_web_net::NetTransport + 'static) -> PageSession {
    let config = crate::RuntimeConfig { wake: Some(std::sync::Arc::new(|| {})), ..Default::default() };
    PageSession::with_transport(makepad_web_types::Size::new(300., 200.), config, transport)
}

#[cfg(test)]
fn read(page: &mut PageSession, source: &str) -> String {
    let value = page.js.as_mut().unwrap().eval_with_host(source, "https://slice.example/", &mut page.host).unwrap();
    page.js.as_mut().unwrap().with_context(Some(&mut page.host), |cx| Ok(cx.to_string(value)?.to_string())).unwrap()
}

/// Polls until `done` tasks ran and gives the turns it took. After each turn that left some, the
/// next is due at once.
#[cfg(test)]
fn turns_until(page: &mut PageSession, done: usize) -> usize {
    for turn in 1..=done {
        let before: usize = read(page, "ran.length").parse().unwrap();
        page.poll(&mut makepad_web_types::FixedTextMeasurer);
        let ran: usize = read(page, "ran.length").parse().unwrap();
        assert!(ran > before, "every turn gets on");
        if ran == done { return turn; }
        assert_eq!(page.next_wakeup(), Some(Duration::ZERO), "{ran} of {done} ran");
    }
    panic!("no more turns than tasks");
}

#[test]
fn queued_tasks_share_a_time_slice_and_none_is_lost() {
    use makepad_web_types::{FixedTextMeasurer, PageCommand};
    let mut page = sliced_page(makepad_web_net::MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://slice.example/".into(), html: String::new() }, &mut FixedTextMeasurer);
    read(&mut page, "var ran = [], work = n => { const end = performance.now() + 2; while (performance.now() < end) {} ran.push(n) };
        var link = new MessageChannel(), cast = [new BroadcastChannel('b'), new BroadcastChannel('b')]; 0");
    let expected = (0..64).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    for queue in [
        "onmessage = e => work(e.data); for (let i = 0; i < 64; i++) postMessage(i, '*'); 0",
        "for (let i = 0; i < 64; i++) setTimeout(work, 0, i); 0",
        "link.port2.onmessage = e => work(e.data); for (let i = 0; i < 64; i++) link.port1.postMessage(i); 0",
        "cast[1].onmessage = e => work(e.data); for (let i = 0; i < 64; i++) cast[0].postMessage(i); 0",
    ] {
        read(&mut page, queue);
        // What a command before an idle time left behind does not count.
        page.host.timers.slice = TaskSlice { spent: true, script_ran: true, ..Default::default() };
        let turns = turns_until(&mut page, 64);
        // 64 tasks of 2 ms are four slices of 32 ms at the least.
        assert!((4..64).contains(&turns), "{turns} turns for {queue}");
        assert_eq!(read(&mut page, "{ const seen = ran.join(); ran.length = 0; seen }"), expected, "{queue}");
    }

    // One source never keeps the others from their turn.
    read(&mut page, "for (let i = 0; i < 8; i++) { link.port1.postMessage('port'); postMessage('window', '*'); setTimeout(work, 0, 'timer') } 0");
    read(&mut page, "work = n => { const end = performance.now() + 40; while (performance.now() < end) {} ran.push(n) }; 0");
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(read(&mut page, "ran.join()"), "port,window,timer");
}

/// Opens https://slice.example/ on `html`, which finds `files` beside it.
#[cfg(test)]
fn open_sliced(html: &str, files: &[(&str, &str, &str)]) -> PageSession {
    use makepad_web_net::{RawHttpResponse, Url};
    use makepad_web_types::{FixedTextMeasurer, PageCommand};
    let mut transport = makepad_web_net::MockTransport::default();
    for (path, kind, body) in files.iter().chain([&("", "text/html", html)]) {
        let mut response = RawHttpResponse::new(200, body.as_bytes().to_vec());
        response.headers.push(("Content-Type".into(), (*kind).into()));
        transport.insert("GET", &Url::parse(&format!("https://slice.example/{path}")).unwrap(), response);
    }
    let mut page = sliced_page(transport);
    page.handle_command(PageCommand::Navigate { url: "https://slice.example/".into() }, &mut FixedTextMeasurer);
    page
}

/// Defines `spin(ms, name)`, a script that takes its time and notes its name in `ran`.
#[cfg(test)]
const SPIN: &str = "<!doctype html><script>var ran = [], spin = (ms, name) => {
    const end = performance.now() + ms; while (performance.now() < end) {} ran.push(name) }</script>";

/// Polls until `done` holds, and gives the most scripts that one turn ran.
#[cfg(test)]
fn poll_until(page: &mut PageSession, mut done: impl FnMut(&mut PageSession) -> bool) -> usize {
    let deadline = Instant::now() + Duration::from_secs(20);
    let (mut ran, mut most) = (0, 0);
    if has_opened(page) { ran = scripts_run(page); }
    while !done(page) {
        assert!(Instant::now() < deadline, "the page never gets there");
        page.poll(&mut makepad_web_types::FixedTextMeasurer);
        let now = if has_opened(page) { scripts_run(page) } else { 0 };
        (most, ran) = (most.max(now - ran), now);
        if !page.host.timers.yielded.is_empty() { assert_eq!(page.next_wakeup(), Some(Duration::ZERO)); }
    }
    most
}

#[cfg(test)]
fn has_opened(page: &PageSession) -> bool { page.host.page.url.to_string() == "https://slice.example/" }

/// The numbered scripts in `ran`.
#[cfg(test)]
fn scripts_run(page: &mut PageSession) -> usize {
    read(page, "typeof ran === 'object' ? ran.filter(n => n >= 0).length : 0").parse().unwrap()
}

#[test]
fn deferred_scripts_and_the_parser_go_on_in_the_next_turn() {
    let work: Vec<String> = (0..12).map(|n| format!("spin(20, {n})")).collect();
    let mut html = format!("{SPIN}<script>addEventListener('DOMContentLoaded', () => ran.push('ready')); addEventListener('load', () => ran.push('load'))</script>");
    for code in &work[..6] { html += &format!("<script>{code}</script>"); }
    let paths: Vec<String> = (6..12).map(|n| format!("{n}.js")).collect();
    for path in &paths { html += &format!("<script defer src={path}></script>"); }
    let files: Vec<_> = paths.iter().zip(&work[6..]).map(|(path, code)| (path.as_str(), "text/javascript", code.as_str())).collect();
    let mut page = open_sliced(&html, &files);
    // Two scripts of 20 ms use up any slice, whichever way the second became ready.
    let most = poll_until(&mut page, |page| !page.is_loading());
    assert!(most <= 2, "{most} scripts in one turn");
    assert_eq!(read(&mut page, "ran.join()"), "0,1,2,3,4,5,6,7,8,9,10,11,ready,load");
}

/// The frame the first script asks for comes before the script behind it.
#[test]
fn a_slow_parser_script_leaves_the_next_one_to_another_turn() {
    use makepad_web_types::{FixedTextMeasurer, PageCommand};
    let html = format!("{SPIN}<p>shown</p><script>spin(40, 'slow'); requestAnimationFrame(() => ran.push('frame'))</script>
        <a id=link href=/>here</a><script>ran.push('marker')</script>");
    let mut page = open_sliced(&html, &[]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !has_opened(&page) {
        assert!(Instant::now() < deadline);
        page.tick(true, &mut FixedTextMeasurer);
    }
    assert_eq!(read(&mut page, "ran.join()"), "slow,frame");
    assert_eq!(page.next_wakeup(), Some(Duration::ZERO));
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(read(&mut page, "ran.join()"), "slow,frame,marker");
    // A link that came after the yield knows that its page was visited.
    let (dom, doc) = (&page.host.page.dom, page.host.page.doc);
    let link = dom.get_element_by_id(doc, "link").unwrap();
    assert!(dom.element_data(link).unwrap().pseudo.0 & makepad_web_dom::PseudoState::VISITED.0 != 0);

    // Markup that a command hands over runs within it; a navigation's has slices without a network.
    page.handle_command(PageCommand::LoadHtml { base_url: "https://slice.example/".into(), html }, &mut FixedTextMeasurer);
    assert_eq!(read(&mut page, "ran.join()"), "slow,marker");
    let shell = "data:text/html,<script>var ran = [], end = performance.now() + 40; while (performance.now() < end) {} ran.push(1)</script><script>ran.push(2)</script>";
    page.handle_command(PageCommand::Navigate { url: shell.into() }, &mut FixedTextMeasurer);
    while page.host.page.url.scheme() != "data" {
        assert!(Instant::now() < deadline);
        page.poll(&mut FixedTextMeasurer);
    }
    assert_eq!(read(&mut page, "ran.join()"), "1");
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(read(&mut page, "ran.join()"), "1,2");
}

/// Modules behind a top-level `await` are ready together, and each asks for the next as it settles.
#[test]
fn ready_modules_behind_a_top_level_await_run_in_slices() {
    let mut html = format!("{SPIN}<script type=module>await new Promise(go => globalThis.go = go)</script>");
    for n in 0..8 { html += &format!("<script type=module>await 0; spin(20, {n}); await 0</script>"); }
    let mut page = open_sliced(&html, &[]);
    poll_until(&mut page, |page| has_opened(page) && read(page, "typeof go") == "function");
    assert_eq!(scripts_run(&mut page), 0);
    read(&mut page, "go(); 0");
    let most = poll_until(&mut page, |page| scripts_run(page) == 8);
    assert!(most <= 2, "{most} modules in one turn");
    assert_eq!(read(&mut page, "ran.join()"), "0,1,2,3,4,5,6,7");
}

#[test]
fn messages_posted_before_a_frame_document_find_the_one_it_replaces() {
    use makepad_web_types::{FixedTextMeasurer, PageCommand};
    let frame = "<script>onmessage = e => parent.ran.push(e.data + location.pathname)</script>";
    let html = format!("{SPIN}<iframe id=b src=/first></iframe><script>
        var at = () => b.contentWindow.location.pathname;
        onmessage = e => {{ if (e.data === 'slow') {{ spin(40, 'slow' + at()); postMessage('again', '*') }} else ran.push(e.data + at()) }}</script>");
    let mut page = open_sliced(&html, &[("first", "text/html", frame), ("second", "text/html", frame)]);
    poll_until(&mut page, |page| !page.is_loading());
    page.handle_command(PageCommand::EvalJs { id: 1, source: "b.src = '/second'; 0".into() }, &mut FixedTextMeasurer);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !page.worker.has_pending_answers() {
        assert!(Instant::now() < deadline, "no answer");
        std::thread::sleep(Duration::from_millis(1));
    }
    read(&mut page, "ran.length = 0; postMessage('slow', '*'); b.contentWindow.postMessage('frame', '*'); postMessage('page', '*'); 0");
    page.poll(&mut FixedTextMeasurer);
    // What a message posts is not waited for: it finds the new document.
    assert_eq!(read(&mut page, "ran.join()"), "slow/first,frame/first,page/first,again/second");
}

#[test]
fn stop_ends_a_parser_and_scripts_left_to_the_next_turn() {
    use makepad_web_types::{FixedTextMeasurer, PageCommand};
    let m = &mut FixedTextMeasurer;
    let inline: String = (0..6).map(|n| format!("<script>spin(20, {n})</script>")).collect();
    // The files arrive while the last parser script runs: one by one they would never fill a slice.
    let deferred = (0..6).map(|n| format!("<script defer src={n}.js></script>")).collect::<String>() + "<script>spin(60, 'parser')</script>";
    let work: Vec<_> = (0..6).map(|n| (format!("{n}.js"), format!("spin(20, {n})"))).collect();
    let files: Vec<_> = work.iter().map(|(path, code)| (path.as_str(), "text/javascript", code.as_str())).collect();
    for scripts in [&inline, &deferred] {
        let mut page = open_sliced(&format!("{SPIN}{scripts}<p id=end></p>"), &files);
        poll_until(&mut page, |page| has_opened(page) && scripts_run(page) > 0 && !page.host.timers.yielded.is_empty());
        let ran = read(&mut page, "addEventListener('load', () => ran.push('load')); ran.join()");
        page.handle_command(PageCommand::Stop, m);
        assert!(!page.is_loading() && page.host.page.parser.is_none());
        assert_ne!(page.next_wakeup(), Some(Duration::ZERO));
        for _ in 0..5 { page.poll(m); }
        assert_eq!(read(&mut page, "document.readyState + ran.join()"), format!("complete{ran}"));
    }

    // Stopping a navigation that never came leaves the page on screen to go on.
    let mut page = open_sliced(&format!("{SPIN}{inline}"), &files);
    poll_until(&mut page, |page| has_opened(page) && scripts_run(page) > 0 && !page.host.timers.yielded.is_empty());
    page.handle_command(PageCommand::Navigate { url: "https://slice.example/never".into() }, m);
    page.handle_command(PageCommand::Stop, m);
    turns_until(&mut page, 6);
    assert_eq!(read(&mut page, "ran.join()"), "0,1,2,3,4,5");

    // A script whose request the navigation canceled has failed, and the one behind it runs.
    let holder = script_holder(&mut page);
    let queue = &mut page.host.page.ordered_scripts;
    queue.extend([FIRST_ID, FIRST_ID + 1].map(|script_id| DeferItem::Classic { script_id, node: holder }));
    page.host.page.async_scripts.insert(FIRST_ID + 2, holder);
    page.host.page.script_sources.insert(FIRST_ID + 1, Ok(ready_script("ran.push('behind')".into())));
    page.handle_command(PageCommand::Navigate { url: "https://slice.example/never".into() }, m);
    page.handle_command(PageCommand::Stop, m);
    for _ in 0..5 { page.poll(m); }
    assert_eq!(read(&mut page, "ran.slice(6).join()"), "error,behind,error");
    assert!(page.host.page.ordered_scripts.is_empty() && page.host.page.async_scripts.is_empty());
}

/// Script ids no page of these tests gets to.
#[cfg(test)]
const FIRST_ID: u64 = 1 << 40;

#[cfg(test)]
fn ready_script(source: String) -> crate::scripts::ExternalScript {
    crate::scripts::ExternalScript { source, url: "https://slice.example/x.js".into(), muted_errors: false, permit: None }
}

/// An element that scripts put in a queue by hand belong to; it notes their errors.
#[cfg(test)]
fn script_holder(page: &mut PageSession) -> NodeId {
    read(page, "{ const s = document.createElement('script'); s.type = 'text/plain'; s.id = 'holder';
        s.onerror = () => ran.push('error'); document.head.append(s) } 0");
    page.host.page.dom.get_element_by_id(page.host.page.doc, "holder").unwrap()
}

/// All of them arrive while the last parser script runs, and so are ready in one turn.
#[test]
fn async_scripts_and_modules_that_arrive_together_run_in_slices() {
    let work: Vec<_> = (0..8).map(|n| (format!("{n}.js"), format!("spin(20, {n})"))).collect();
    let files: Vec<_> = work.iter().map(|(path, code)| (path.as_str(), "text/javascript", code.as_str())).collect();
    for kind in ["", "type=module"] {
        let mut html = format!("{SPIN}<script>addEventListener('load', () => ran.push('load'))</script>");
        for (path, _) in &work { html += &format!("<script async {kind} src={path}></script>"); }
        html += "<script>spin(60, 'parser')</script>";
        let mut page = open_sliced(&html, &files);
        let most = poll_until(&mut page, |page| !page.is_loading());
        assert!(most <= 2, "{most} async scripts in one turn, {kind}");
        assert_eq!(read(&mut page, "ran.length + ran.at(-1)"), "10load", "load waits for them, {kind}");
        assert_eq!(scripts_run(&mut page), 8);
    }

    // One by one: a script that is ready in a spent slice, or behind another queue, waits.
    let mut page = open_sliced(SPIN, &[]);
    poll_until(&mut page, |page| !page.is_loading());
    let holder = script_holder(&mut page);
    let events = &mut Vec::new();
    page.begin_task_slice();
    for n in 0..3 {
        page.host.page.async_scripts.insert(FIRST_ID + n, holder);
        page.host.page.script_sources.insert(FIRST_ID + n, Ok(ready_script(format!("spin(40, {n})"))));
        page.run_async_script(AsyncScript::Classic(FIRST_ID + n), events);
    }
    assert_eq!(read(&mut page, "ran.join()"), "0");
    assert_eq!(page.next_wakeup(), Some(Duration::ZERO));
    assert_eq!(turns_until(&mut page, 3), 2);
    assert_eq!(read(&mut page, "ran.join()"), "0,1,2");
}

#[test]
fn a_script_the_parser_waits_for_leaves_a_spent_slice_alone() {
    let mut page = open_sliced(&format!("{SPIN}<script>spin(40, 0)</script><script>ran.push(1)</script>"), &[]);
    poll_until(&mut page, |page| has_opened(page) && scripts_run(page) == 1);
    let holder = script_holder(&mut page);
    page.host.page.parser_blocked_on = Some(FIRST_ID);
    page.host.page.blocking_script = Some(holder);
    page.host.page.script_sources.insert(FIRST_ID, Ok(ready_script("ran.push('blocking')".into())));
    // The turn's slice is used up as the answer comes, or its style sheet does.
    page.host.timers.slice = TaskSlice { spent: true, script_ran: true, ..Default::default() };
    page.host.page.style_blocked = Some(crate::page::StyleBlocked::External(FIRST_ID));
    page.resume_style_blocked(&mut Vec::new());
    assert_eq!(read(&mut page, "ran.join()"), "0");
    page.poll(&mut makepad_web_types::FixedTextMeasurer);
    assert_eq!(read(&mut page, "ran.join()"), "0,blocking,1");
}

/// Ordered scripts that arrive in every turn, ahead of the turn's other work, take turns with the parser.
#[test]
fn ordered_scripts_that_keep_arriving_do_not_starve_the_parser() {
    let inline: String = (0..4).map(|_| "<script>spin(40, 'parser')</script>").collect();
    let mut page = open_sliced(&format!("{SPIN}{inline}"), &[]);
    poll_until(&mut page, |page| has_opened(page) && page.host.timers.yielded == [ScriptQueue::Document]);
    let holder = script_holder(&mut page);
    let events = &mut Vec::new();
    for n in 0..6 {
        page.host.page.ordered_scripts.push_back(DeferItem::Classic { script_id: FIRST_ID + n, node: holder });
        page.host.page.script_sources.insert(FIRST_ID + n, Ok(ready_script("spin(40, 'ordered')".into())));
        page.begin_task_slice();
        page.drain_ordered(events);
        page.run_timers(events);
    }
    assert_eq!(read(&mut page, "ran.join()"), "parser,parser,ordered,parser,ordered,parser,ordered");
}

#[test]
fn scripts_of_a_frame_run_in_slices() {
    let mut frame = String::from("<script>var spin = parent.spin; addEventListener('DOMContentLoaded', () => parent.ran.push('ready'))</script>");
    for n in 0..5 { frame += &format!("<script>spin(20, {n})</script>"); }
    for n in 5..10 { frame += &format!("<script defer src={n}.js></script>"); }
    frame += "<script src=10.js></script>";
    let work: Vec<_> = (5..11).map(|n| (format!("{n}.js"), format!("spin(20, {n})"))).collect();
    let mut files: Vec<_> = work.iter().map(|(path, code)| (path.as_str(), "text/javascript", code.as_str())).collect();
    files.push(("frame", "text/html", &frame));
    let mut page = open_sliced(&format!("{SPIN}<iframe src=/frame onload=\"ran.push('load')\"></iframe>"), &files);
    let most = poll_until(&mut page, |page| !page.is_loading());
    assert!(most <= 2, "{most} frame scripts in one turn");
    assert_eq!(read(&mut page, "ran.join()"), "0,1,2,3,4,10,5,6,7,8,9,ready,load");
}

/// The markup of a `srcdoc` document needs no request to hold the page's `load`, nor does a blank one.
#[test]
fn load_waits_for_the_scripts_of_an_inline_frame_document() {
    let inline: String = (0..4).map(|n| format!("<script>parent.spin(40, {n})</script>")).collect();
    let html = format!("{SPIN}<script>addEventListener('load', () => ran.push('load'))</script>
        <iframe srcdoc='{inline}' onload=\"ran.push('srcdoc')\"></iframe><iframe src=about:blank onload=\"ran.push('blank')\"></iframe>");
    let mut page = open_sliced(&html, &[]);
    let most = poll_until(&mut page, |page| has_opened(page) && read(page, "ran.includes('load')") == "true");
    assert_eq!(most, 1, "{most} scripts in one turn");
    assert_eq!(read(&mut page, "ran.filter(n => n !== 'blank').join()"), "0,1,2,3,srcdoc,load");
    assert_eq!(read(&mut page, "ran.length + ran.at(-1)"), "7load");
    assert_eq!(page.outstanding, 0);
}

/// Answers for `/late…` only once `released` is dropped.
#[cfg(test)]
struct LateNetwork {
    mock: makepad_web_net::MockTransport,
    released: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

#[cfg(test)]
impl makepad_web_net::NetTransport for LateNetwork {
    fn round_trip(&self, request: &makepad_web_net::RawHttpRequest, limits: &makepad_web_net::NetLimits)
        -> Result<makepad_web_net::RawHttpResponse, makepad_web_net::NetError> {
        if request.url.path().starts_with("/late") { let _ = self.released.lock().unwrap().recv(); }
        self.mock.round_trip(request, limits)
    }
}

#[test]
fn a_frame_goes_on_when_a_stopped_navigation_canceled_its_scripts() {
    use makepad_web_net::{RawHttpResponse, Url};
    use makepad_web_types::{FixedTextMeasurer, PageCommand};
    let m = &mut FixedTextMeasurer;
    let script = |kind: &str, name: &str| format!("<script {kind} src=/late-{name}.js onerror=\"parent.ran.push(`{name}`)\"></script>");
    let frame = script("defer", "defer") + &script("async", "async") + &script("", "blocking") + "<script>parent.ran.push(`behind`)</script>";
    for source in ["src=/frame".to_owned(), format!("srcdoc='{frame}'")] {
        let html = format!("{SPIN}<script>addEventListener('load', () => ran.push('load'))</script>
            <iframe {source} onload=\"ran.push('frame')\"></iframe><iframe src=/late-frame></iframe>");
        let mut mock = makepad_web_net::MockTransport::default();
        for (path, body) in [("", &html), ("frame", &frame)] {
            let mut response = RawHttpResponse::new(200, body.as_bytes().to_vec());
            response.headers.push(("Content-Type".into(), "text/html".into()));
            mock.insert("GET", &Url::parse(&format!("https://slice.example/{path}")).unwrap(), response);
        }
        let (release, released) = std::sync::mpsc::channel();
        let mut page = sliced_page(LateNetwork { mock, released: released.into() });
        page.handle_command(PageCommand::Navigate { url: "https://slice.example/".into() }, m);
        poll_until(&mut page, |page| page.host.frames.by_iframe.values().any(|f| f.blocking_script.is_some())
            && page.host.frames.by_iframe.values().any(|f| f.pending_doc_url.is_some()));
        assert_eq!(read(&mut page, "ran.length"), "0");
        page.handle_command(PageCommand::Navigate { url: "https://slice.example/never".into() }, m);
        page.handle_command(PageCommand::Stop, m);
        drop(release);
        poll_until(&mut page, |page| read(page, "ran.includes('load')") == "true");
        assert_eq!(read(&mut page, "ran.filter(n => n !== 'async').join()"), "blocking,behind,defer,frame,load");
        assert_eq!(read(&mut page, "ran.filter(n => n === 'async').length"), "1");
        assert!(page.host.frames.by_iframe.values().all(|f| !f.counting_load));
        assert_eq!(page.outstanding, 0);
    }
}

/// A module script that awaits an `import()` the navigation canceled holds nothing back any more.
#[test]
fn a_frame_goes_on_when_a_stopped_navigation_canceled_an_import() {
    use makepad_web_net::{RawHttpResponse, Url};
    use makepad_web_types::{FixedTextMeasurer, PageCommand};
    let m = &mut FixedTextMeasurer;
    let frame = "<script type=module>parent.ran.push(`module`); try { await import(`/late-mod.js`) } catch { parent.ran.push(`rejected`) }</script>
        <script defer src=/defer.js></script>";
    let html = format!("{SPIN}<script>addEventListener('load', () => ran.push('load'))</script><iframe src=/frame onload=\"ran.push('frame')\"></iframe>");
    let mut mock = makepad_web_net::MockTransport::default();
    for (path, kind, body) in [("", "text/html", html.as_str()), ("frame", "text/html", frame), ("defer.js", "text/javascript", "parent.ran.push('defer')")] {
        let mut response = RawHttpResponse::new(200, body.as_bytes().to_vec());
        response.headers.push(("Content-Type".into(), kind.into()));
        mock.insert("GET", &Url::parse(&format!("https://slice.example/{path}")).unwrap(), response);
    }
    let (release, released) = std::sync::mpsc::channel();
    let mut page = sliced_page(LateNetwork { mock, released: released.into() });
    page.handle_command(PageCommand::Navigate { url: "https://slice.example/".into() }, m);
    poll_until(&mut page, |page| page.host.frames.by_iframe.values().any(|f| f.modules.evaluating_defer && !f.script_sources.is_empty())
        && read(page, "ran.join()") == "module");
    page.handle_command(PageCommand::Navigate { url: "https://slice.example/never".into() }, m);
    page.handle_command(PageCommand::Stop, m);
    drop(release);
    poll_until(&mut page, |page| read(page, "ran.includes('load') && ran.includes('rejected')") == "true");
    assert_eq!(read(&mut page, "ran.filter(n => n !== 'rejected').join()"), "module,defer,frame,load");
    assert_eq!(read(&mut page, "ran.length"), "5");
    assert!(page.host.frames.by_iframe.values().all(|f| !f.counting_load && !f.modules.has_script_loads()));
    assert_eq!(page.outstanding, 0);
}
