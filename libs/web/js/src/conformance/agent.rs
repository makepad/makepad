//! Multi-agent Test262 `$262.agent` host and timer queue for `Atomics` tests.
//!
//! Pure-Rust, zero-`unsafe` implementation using `std::thread`, `Mutex`, and
//! `Condvar`. Each worker agent runs in its own `JsRuntime` with `can_block = true`
//! and shares `SharedArrayBuffer` backing blocks via `Arc<SharedBlock>`.

use crate::builtins::shared_buffer::SharedBlock;
use crate::bytecode::JsBudget;
use crate::error::JsException;
use crate::gc::{GcTracer, HostTraceHook};
use crate::object::{HostClassId, PropFlags};
use crate::value::{f64_to_int32, JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use crate::JsRuntime;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
/// Hard ceiling on a single async test's event loop so a buggy test never hangs.
pub(crate) const MAX_EVENT_LOOP_WALL: Duration = Duration::from_secs(25);

/// Shared state across the main test agent and every worker spawned by
/// `$262.agent.start`.
pub(crate) struct AgentCluster {
    pub start_instant: Instant,
    pub cancel: Arc<AtomicBool>,
    reports: Mutex<VecDeque<String>>,
    broadcasts: Mutex<Vec<(Arc<SharedBlock>, i32)>>,
    broadcast_cv: Condvar,
    budget: JsBudget,
    max_microtasks: usize,
}

impl AgentCluster {
    pub(crate) fn new(budget: JsBudget, max_microtasks: usize) -> Arc<Self> {
        Arc::new(Self {
            start_instant: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            reports: Mutex::new(VecDeque::new()),
            broadcasts: Mutex::new(Vec::new()),
            broadcast_cv: Condvar::new(),
            budget,
            max_microtasks,
        })
    }

    pub(crate) fn cancel_all(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.broadcast_cv.notify_all();
    }
}

pub(crate) struct PendingTimer {
    pub due: Instant,
    pub callback: JsValue,
}

/// Per-agent timer queue and worker handles owned by `Test262Host`.
pub(crate) struct AgentState {
    pub cluster: Arc<AgentCluster>,
    pub timers: Vec<PendingTimer>,
    workers: Vec<JoinHandle<()>>,
}

impl AgentState {
    pub(crate) fn new(budget: JsBudget, max_microtasks: usize) -> Self {
        Self { cluster: AgentCluster::new(budget, max_microtasks), timers: Vec::new(), workers: Vec::new() }
    }

    pub(crate) fn mark_roots(&self, tracer: &mut GcTracer<'_>) {
        for t in &self.timers {
            tracer.mark_value(t.callback);
        }
    }

    pub(crate) fn next_timer_deadline(&self) -> Option<Instant> {
        self.timers.iter().map(|t| t.due).min()
    }

    pub(crate) fn has_timers(&self) -> bool {
        !self.timers.is_empty()
    }

    pub(crate) fn pop_due_timers(&mut self) -> Vec<JsValue> {
        let now = Instant::now();
        let mut due = Vec::new();
        let mut remaining = Vec::with_capacity(self.timers.len());
        for t in std::mem::take(&mut self.timers) {
            if t.due <= now {
                due.push(t.callback);
            } else {
                remaining.push(t);
            }
        }
        self.timers = remaining;
        due
    }

    pub(crate) fn shutdown(&mut self) {
        self.cluster.cancel_all();
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for AgentState {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct WorkerHost {
    cluster: Arc<AgentCluster>,
    next_broadcast: usize,
    left: bool,
    timers: Vec<PendingTimer>,
}

impl HostTraceHook for WorkerHost {
    fn mark_host_roots(&mut self, tracer: &mut GcTracer<'_>) {
        for t in &self.timers {
            tracer.mark_value(t.callback);
        }
    }
    fn trace_host_object(&mut self, _class_id: HostClassId, _data_id: u64, _tracer: &mut GcTracer<'_>) {}
    fn finalize_host_object(&mut self, _class_id: HostClassId, _data_id: u64) {}
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

fn worker_host<'a>(cx: &'a mut JsContext<'_>) -> Option<&'a mut WorkerHost> {
    cx.host.as_mut().and_then(|h| h.as_any_mut()).and_then(|a| a.downcast_mut::<WorkerHost>())
}

fn cluster_of(cx: &mut JsContext<'_>) -> Option<Arc<AgentCluster>> {
    if let Some(h) = super::harness::host(cx) {
        return h.agent.as_ref().map(|a| Arc::clone(&a.cluster));
    }
    worker_host(cx).map(|w| Arc::clone(&w.cluster))
}

fn arg(args: &[JsValue], i: usize) -> JsValue {
    args.get(i).copied().unwrap_or(JsValue::UNDEFINED)
}

fn sleep_cancelable(ms: f64, cancel: &AtomicBool) {
    if !ms.is_finite() || ms <= 0.0 {
        return;
    }
    let dur = Duration::from_secs_f64((ms / 1000.0).min(60.0));
    let deadline = Instant::now() + dur;
    while !cancel.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(10)));
    }
}

fn agent_start(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let script = cx.to_string(arg(args, 0))?.to_string();
    let Some(cluster) = super::harness::host(cx).and_then(|h| h.agent.as_ref()).map(|a| Arc::clone(&a.cluster)) else {
        return Err(cx.vm.type_error("$262.agent.start is only available on the main agent"));
    };
    let next_broadcast = cluster.broadcasts.lock().unwrap_or_else(|e| e.into_inner()).len();
    let ready = Arc::new((Mutex::new(false), Condvar::new()));
    let ready_worker = Arc::clone(&ready);
    let handle = std::thread::Builder::new()
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || run_worker(cluster, next_broadcast, script, ready_worker))
        .map_err(|e| cx.vm.type_error(&format!("failed to spawn agent thread: {e}")))?;
    // Wait until the worker runtime finishes booting so `broadcast` + `waitUntil`
    // immediately observe an active worker without burning spin-loop fuel.
    let (lock, cv) = &*ready;
    let mut is_ready = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !*is_ready {
        is_ready = cv.wait(is_ready).unwrap_or_else(|e| e.into_inner());
    }
    if let Some(agent) = super::harness::host(cx).and_then(|h| h.agent.as_mut()) {
        agent.workers.push(handle);
    }
    Ok(JsValue::UNDEFINED)
}

fn agent_broadcast(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let sab = arg(args, 0);
    let Some(block) = sab.as_obj().and_then(|o| cx.vm.heap.shared_block(o).cloned()) else {
        return Err(cx.vm.type_error("$262.agent.broadcast requires a SharedArrayBuffer"));
    };
    let id = if args.len() > 1 { f64_to_int32(cx.to_number(arg(args, 1))?) } else { 0 };
    if let Some(cluster) = cluster_of(cx) {
        let mut list = cluster.broadcasts.lock().unwrap_or_else(|e| e.into_inner());
        list.push((block, id));
        cluster.broadcast_cv.notify_all();
    }
    Ok(JsValue::UNDEFINED)
}

fn agent_receive_broadcast(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let cb = arg(args, 0);
    if !cx.vm.is_callable(cb) {
        return Err(cx.vm.type_error("$262.agent.receiveBroadcast requires a callable"));
    }
    let (cluster, idx) = {
        let Some(w) = worker_host(cx) else {
            return Err(cx.vm.type_error("$262.agent.receiveBroadcast is only valid inside a worker agent"));
        };
        (Arc::clone(&w.cluster), w.next_broadcast)
    };
    let received = {
        let mut list = cluster.broadcasts.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if idx < list.len() {
                break Some(list[idx].clone());
            }
            if cluster.cancel.load(Ordering::SeqCst) {
                break None;
            }
            let (guard, _) =
                cluster.broadcast_cv.wait_timeout(list, Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner());
            list = guard;
        }
    };
    let Some((block, id)) = received else {
        return Ok(JsValue::UNDEFINED);
    };
    if let Some(w) = worker_host(cx) {
        w.next_broadcast = idx + 1;
    }
    let sab_obj = cx.vm.wrap_shared_buffer(block);
    cx.root(JsValue::from_obj(sab_obj));
    cx.call(cb, JsValue::UNDEFINED, &[JsValue::from_obj(sab_obj), JsValue::from_i32(id)])?;
    Ok(JsValue::UNDEFINED)
}

fn agent_report(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let text = cx.to_string(arg(args, 0))?.to_string();
    if let Some(cluster) = cluster_of(cx) {
        cluster.reports.lock().unwrap_or_else(|e| e.into_inner()).push_back(text);
    }
    Ok(JsValue::UNDEFINED)
}

fn agent_get_report(cx: &mut JsContext<'_>, _this: JsValue, _args: &[JsValue]) -> Result<JsValue, JsException> {
    let next = cluster_of(cx).and_then(|c| c.reports.lock().unwrap_or_else(|e| e.into_inner()).pop_front());
    match next {
        Some(text) => Ok(cx.vm.new_string(&text)),
        None => Ok(JsValue::NULL),
    }
}

fn agent_sleep(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let ms = cx.to_number(arg(args, 0))?;
    if let Some(cluster) = cluster_of(cx) {
        sleep_cancelable(ms, &cluster.cancel);
    }
    Ok(JsValue::UNDEFINED)
}

fn agent_monotonic_now(cx: &mut JsContext<'_>, _this: JsValue, _args: &[JsValue]) -> Result<JsValue, JsException> {
    let ms = cluster_of(cx).map_or(0.0, |c| c.start_instant.elapsed().as_secs_f64() * 1000.0);
    Ok(JsValue::number(ms))
}

fn agent_leaving(cx: &mut JsContext<'_>, _this: JsValue, _args: &[JsValue]) -> Result<JsValue, JsException> {
    if let Some(w) = worker_host(cx) {
        w.left = true;
    }
    Ok(JsValue::UNDEFINED)
}

fn native_set_timeout(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let cb = arg(args, 0);
    if !cx.vm.is_callable(cb) {
        return Err(cx.vm.type_error("setTimeout callback must be callable"));
    }
    let delay = if args.len() > 1 {
        let d = cx.to_number(arg(args, 1))?;
        if d.is_finite() && d > 0.0 { d.min(60_000.0) } else { 0.0 }
    } else {
        0.0
    };
    let due = Instant::now() + Duration::from_secs_f64(delay / 1000.0);
    if let Some(h) = super::harness::host(cx) {
        if let Some(agent) = h.agent.as_mut() {
            agent.timers.push(PendingTimer { due, callback: cb });
        }
    } else if let Some(w) = worker_host(cx) {
        w.timers.push(PendingTimer { due, callback: cb });
    }
    Ok(JsValue::from_i32(0))
}

/// Builds the `$262.agent` object and installs it on `obj_262`.
pub(crate) fn install_agent_object(vm: &mut Vm, obj_262: ObjId, install_global_set_timeout: bool) {
    let agent = vm.new_object();
    let fns: [(&str, u16, crate::vm::NativeCallback); 8] = [
        ("start", 1, agent_start),
        ("broadcast", 2, agent_broadcast),
        ("receiveBroadcast", 1, agent_receive_broadcast),
        ("report", 1, agent_report),
        ("getReport", 0, agent_get_report),
        ("sleep", 1, agent_sleep),
        ("monotonicNow", 0, agent_monotonic_now),
        ("leaving", 0, agent_leaving),
    ];
    for (name, len, f) in fns {
        let func = vm.new_native_fn(name, len, f, false);
        let key = vm.atoms.intern(name);
        vm.define_value(agent, key, JsValue::from_obj(func), PropFlags::HIDDEN);
    }
    let st = vm.new_native_fn("setTimeout", 2, native_set_timeout, false);
    let st_key = vm.atoms.intern("setTimeout");
    vm.define_value(agent, st_key, JsValue::from_obj(st), PropFlags::HIDDEN);
    if install_global_set_timeout {
        let global = vm.global;
        vm.define_value(global, st_key, JsValue::from_obj(st), PropFlags::HIDDEN);
    }
    let key = vm.atoms.intern("agent");
    vm.define_value(obj_262, key, JsValue::from_obj(agent), PropFlags::HIDDEN);
}

fn run_worker(cluster: Arc<AgentCluster>, next_broadcast: usize, script: String, ready: Arc<(Mutex<bool>, Condvar)>) {
    let mut rt = JsRuntime::with_budget(cluster.budget);
    rt.set_can_block(true);
    rt.vm.wait_cancel = Some(Arc::clone(&cluster.cancel));
    let global = rt.vm.global;
    let obj_262 = rt.vm.new_object();
    install_agent_object(&mut rt.vm, obj_262, true);
    let key = rt.vm.atoms.intern("$262");
    rt.vm.define_value(global, key, JsValue::from_obj(obj_262), PropFlags::HIDDEN);
    rt.vm.charge_atoms();
    {
        let (lock, cv) = &*ready;
        let mut is_ready = lock.lock().unwrap_or_else(|e| e.into_inner());
        *is_ready = true;
        cv.notify_one();
    }
    let mut host = WorkerHost { cluster: Arc::clone(&cluster), next_broadcast, left: false, timers: Vec::new() };
    let _ = rt.eval_with_host(&script, "<agent>", &mut host);
    let started = Instant::now();
    loop {
        let _ = rt.run_microtasks_bounded(cluster.max_microtasks, Some(&mut host), |_, _| Ok(()));
        if rt.poll_async_waiters() {
            continue;
        }
        let now = Instant::now();
        let mut due = Vec::new();
        let mut remaining = Vec::with_capacity(host.timers.len());
        for t in std::mem::take(&mut host.timers) {
            if t.due <= now { due.push(t.callback); } else { remaining.push(t); }
        }
        host.timers = remaining;
        if !due.is_empty() {
            for cb in due {
                let _ = rt.enter(Some(&mut host), |cx| cx.call(cb, JsValue::UNDEFINED, &[]));
            }
            continue;
        }
        if host.left || cluster.cancel.load(Ordering::SeqCst) || started.elapsed() > MAX_EVENT_LOOP_WALL {
            break;
        }
        if !rt.has_pending_atomic_waiters() && host.timers.is_empty() && !rt.has_pending_microtasks() {
            break;
        }
        let next_dl = [rt.vm.next_atomic_waiter_deadline(), host.timers.iter().map(|t| t.due).min()]
            .into_iter()
            .flatten()
            .min();
        let wait = next_dl.map_or(Duration::from_millis(2), |dl| dl.saturating_duration_since(Instant::now()).min(Duration::from_millis(2)));
        std::thread::sleep(wait.max(Duration::from_micros(200)));
    }
}
