//! The turn plumbing of a document: fuel, error reports, microtask checkpoints and console eval.
#![forbid(unsafe_code)]
use crate::js_host::{format_value, report_throw};
use crate::session::{Events, PageSession};
use crate::RuntimeEvent;
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsException};
use makepad_web_dom::NodeId;
use makepad_web_types::PageEvent;
use std::time::{Duration, Instant};

/// Names the limit that ended a script, so a page author can tell a runaway loop from a
/// heap overrun.
fn budget_message(js: &makepad_js::JsRuntime, config: &crate::RuntimeConfig) -> String {
    use makepad_js::BudgetLimit;
    let budget = js.budget();
    match js.last_budget_limit() {
        Some(BudgetLimit::Operations) => {
            format!("Script aborted: execution budget exceeded ({} operations in one turn)", budget.ops_remaining)
        }
        Some(BudgetLimit::RunTime) => format!(
            "Script aborted: execution budget exceeded (ran {} s without returning to the event loop)",
            budget.max_run_time.unwrap_or_default().as_secs_f64()
        ),
        Some(BudgetLimit::Heap) => {
            format!("Script aborted: JavaScript heap limit exceeded ({} MB)", budget.max_heap_bytes >> 20)
        }
        Some(BudgetLimit::Stopped) => "Script aborted: the page was stopped".into(),
        Some(BudgetLimit::RegExpSteps) => format!(
            "Script aborted: regular expression step budget exceeded ({} steps)",
            budget.max_regex_steps
        ),
        Some(BudgetLimit::Microtasks) => format!(
            "Script aborted: more than {} microtasks in one checkpoint",
            config.max_microtasks_per_turn
        ),
        None => "Script aborted: execution budget exceeded".into(),
    }
}

impl PageSession {
    pub(crate) fn set_fuel(&mut self, ops: u64) {
        self.host.inline_script_count = 0;
        if let Some(js) = &mut self.js {
            let mut budget = js.budget(); budget.ops_remaining = ops; budget.max_run_time = self.config.turn_time_budget;
            js.set_budget(budget);
        }
    }
    pub(crate) fn record_ops(&mut self) {
        if let Some(js) = &self.js { self.stats.js_ops = self.stats.js_ops.saturating_add(js.last_ops_used()); }
    }

    /// One host entry with the turn budget. The caller handles the result
    /// before running any further script. `None` means scripting is disabled.
    pub(crate) fn script_entry<T>(&mut self, f: impl FnOnce(&mut JsContext) -> JsResult<T>) -> Option<JsResult<T>> {
        self.set_fuel(self.config.turn_ops_budget);
        let result = self.js.as_mut()?.with_context(Some(&mut self.host), |cx| cx.with_temp_roots(f));
        self.record_ops();
        Some(result)
    }

    /// Report a callback's exception in the usual way. The caller decides
    /// which window owns its microtask checkpoint.
    pub(crate) fn invoke_callback<T>(&mut self, f: impl FnOnce(&mut JsContext) -> JsResult<T>) -> bool {
        let Some(result) = self.script_entry(f) else { return false };
        if let Err(e) = result { self.report_error(e); }
        true
    }

    /// A callback and the microtasks it queued. Throwing does not skip the checkpoint.
    pub(crate) fn run_js_task<T>(&mut self, events: &mut Events, task: impl FnOnce(&mut JsContext) -> JsResult<T>) -> bool {
        if !self.invoke_callback(task) { return false; }
        self.microtasks(events);
        true
    }

    /// Runs `task` in the window of the active document `doc`, then what it left for later;
    /// false once another page is shown.
    pub(crate) fn run_task_in(&mut self, doc: NodeId, events: &mut Events, task: impl FnOnce(&mut JsContext) -> JsResult<()>) -> bool {
        let shown = self.document;
        let frame = (doc != self.host.page.doc).then(|| self.host.frames.frame_of_doc(doc));
        if !self.run_js_task(events, |cx| crate::frames::with_frame(cx, frame, task)) { return false; }
        self.after_turn(events);
        self.document == shown
    }

    pub(crate) fn report_error(&mut self, error: JsException) {
        self.report_script_error(error, "", 0, 0);
    }
    pub(crate) fn report_script_error(&mut self, error: JsException, filename: &str, lineno: u32, colno: u32) {
        let Some(js) = &mut self.js else { return };
        if let JsException::Thrown(e) = error {
            let formatted = js.with_context(Some(&mut self.host), |cx| {
                let mark = cx.root_mark(); cx.root(e);
                let result = if !filename.is_empty() || lineno > 0 || self.config.worker_scope.is_some() {
                    crate::events_extra::report_exception_at(cx, e, filename, lineno, colno)
                } else {
                    report_throw(cx, e)
                };
                cx.root_reset(mark); result
            });
            self.record_ops();
            if formatted.is_ok() { return; }
        }
        self.host.sub.idb.requests.cleanup_after_turn_error();
        self.host.discard_mutations();
        self.js.as_mut().unwrap().clear_microtasks();
        self.host.js_errors += 1;
        let message = budget_message(self.js.as_ref().unwrap(), &self.config);
        self.host.console(3, message);
        // The engine empties its job queue as it aborts, so how many there were is not known. Once
        // a document: a page that keeps overrunning would fill its console.
        let overran = self.js.as_ref().unwrap().last_budget_limit() == Some(makepad_js::BudgetLimit::RunTime);
        if overran && !std::mem::replace(&mut self.host.timers.dropped_jobs_told, true) {
            self.host.console(2, "Promise reactions queued when the script was aborted were dropped: what awaits them never goes on".into());
        }
    }

    /// A microtask checkpoint, then rejection reports, for as long as either leads to more.
    /// Promise reactions and `await` continuations see the global object and document of
    /// the frame the checkpoint belongs to ([`FrameRegistry::checkpoint_frame`]).
    ///
    /// [`FrameRegistry::checkpoint_frame`]: crate::frames::FrameRegistry::checkpoint_frame
    pub(crate) fn microtasks(&mut self, events: &mut Events) {
        let realm = self.host.frames.checkpoint_frame.take()
            .filter(|&f| self.host.frames.by_iframe.get(&f).is_some_and(|st| st.active && st.js.is_some()));
        let Some(frame) = realm else { return self.microtask_checkpoint(events) };
        let prev = self.switch_realm(Some(frame));
        self.microtask_checkpoint(events);
        self.switch_realm(prev);
        // Reports left for the next turn are this frame's still.
        if self.has_pending_rejections() { self.host.frames.checkpoint_frame = Some(frame); }
    }

    /// A microtask checkpoint of a task of `frame` (`None` = the top-level document).
    pub(crate) fn microtasks_in(&mut self, frame: Option<NodeId>, events: &mut Events) {
        self.host.frames.checkpoint_frame = frame;
        self.microtasks(events);
    }

    /// The jobs of one checkpoint, and those that the mutation records and rejection reports in
    /// between queue, share one turn's budget: past it the rest is aborted, and logged, as for a
    /// script that never returns. Each report is a task of its own in HTML, so a chain of them
    /// lets the page go on after a slice; the next turn, due at once, has the others.
    fn microtask_checkpoint(&mut self, events: &mut Events) {
        const REPORT_SLICE: Duration = Duration::from_millis(16);
        let started = Instant::now();
        let mut ops = self.config.turn_ops_budget;
        let mut first_report = None;
        let mut ran = false;
        loop {
            self.queue_pending_mutations();
            let Some(js) = self.js.as_ref() else { return };
            let jobs = js.has_pending_microtasks();
            if jobs {
                ran = true;
                self.set_fuel(ops);
                let js = self.js.as_mut().unwrap();
                let mut budget = js.budget();
                budget.max_run_time = budget.max_run_time.map(|time| time.saturating_sub(started.elapsed()));
                js.set_budget(budget);
                let result = js.run_microtasks_bounded(self.config.max_microtasks_per_turn, Some(&mut self.host), report_throw);
                ops = ops.saturating_sub(js.last_ops_used());
                self.record_ops();
                if let Err(e) = result {
                    self.host.sub.idb.requests.cleanup_after_turn_error();
                    // The message names the whole budget, not what this round had left of it.
                    self.set_fuel(self.config.turn_ops_budget);
                    self.report_error(e);
                    break;
                }
            }
            if let Some(js) = self.js.as_mut().filter(|js| js.has_pending_rejections()) {
                let (unhandled, handled) = js.defer_promise_rejections();
                for (handled, list) in [(true, handled), (false, unhandled)] {
                    for (promise, reason) in list {
                        self.host.page.dom_tasks.push_back(crate::events_extra::DomTask::Rejection { promise, reason, handled });
                    }
                }
            }
            // A parser-inserted script and a rendering update finish their
            // synchronous work before the next DOM manipulation task runs.
            if !self.host.page.dom_tasks.is_empty() && !self.host.events.defer_dom_tasks
                && self.host.frames.insertion_point_doc.is_none() && self.host.raf_running.is_empty()
                && self.pending.is_none() {
                if first_report.get_or_insert_with(Instant::now).elapsed() >= REPORT_SLICE { break; }
                ran = true;
                let doc = self.document;
                self.run_dom_task(events);
                if self.document != doc { return; }
            } else if !jobs { break; }
        }
        if let Some(js) = &mut self.js {
            let mut budget = js.budget();
            if budget.max_run_time != self.config.turn_time_budget {
                budget.max_run_time = self.config.turn_time_budget;
                js.set_budget(budget);
            }
        }
        // This top-level checkpoint completes even when the job queue was empty.
        self.host.sub.idb.requests.deactivate_pending();
        self.host.media_playback.position_task = self.host.media_playback.position_task.wrapping_add(1);
        if ran { events.append(&mut self.host.events_out); }
    }
    /// Whether promise rejections wait to be reported to the page.
    pub(crate) fn has_pending_rejections(&self) -> bool {
        self.js.as_ref().is_some_and(|js| js.has_pending_rejections())
    }
    pub(crate) fn eval_command(&mut self, id: u64, source: &str, events: &mut Events) {
        self.set_fuel(self.config.script_ops_budget);
        // The console's own variables: `$0` is the inspected element, `$_` the last result.
        self.devtools_bind_inspected();
        let Some(js) = &mut self.js else {
            events.push(RuntimeEvent::Page(PageEvent::EvalResult { id, ok: false, value: "JavaScript disabled".into() }));
            return;
        };
        let timed = self.host.sub.devtools.start_js();
        let result = {
            let result = js.eval_with_host(source,"<console>",&mut self.host);
            self.record_ops();
            result.and_then(|v| {
                let result = self.js.as_mut().unwrap().with_context(Some(&mut self.host), |cx| {
                    let mark = cx.root_mark(); cx.root(v);
                    let _ = crate::js_host::with_host(cx, |vm, h| { crate::devtools_inspect::bind_console_var(vm, h, 1, v); Ok(()) });
                    let result = format_value(cx,v); cx.root_reset(mark); result
                });
                self.record_ops(); result
            })
        };
        let (ok,value) = match result {
            Ok(v) => (true,v),
            Err(e) => {
                let told = self.host.events_out.len();
                self.report_error(e);
                // The error itself, not a warning about what it led to.
                let message = self.host.events_out.iter().skip(told).rev().find_map(|e| match e {
                    RuntimeEvent::Page(PageEvent::Console {level: 3,message}) => Some(message.clone()), _ => None,
                }).unwrap_or_else(|| "uncaught exception".into());
                (false,message)
            }
        };
        self.host.sub.devtools.end_js(timed, |p| &mut p.js_exec_us);
        self.microtasks(events);
        self.after_turn(events);
        events.push(RuntimeEvent::Page(PageEvent::EvalResult {id,ok,value}));
    }
}

#[test]
fn checkpoint_restores_time_and_defers_rejections_after_an_abort() {
    use makepad_js::JsValue;
    use makepad_web_net::MockTransport;
    use makepad_web_types::Size;

    let config = crate::RuntimeConfig { turn_ops_budget: 10_000, ..Default::default() };
    let mut page = PageSession::with_transport(Size::new(400., 300.), config, MockTransport::default());
    let mut events = Vec::new();
    page.js.as_mut().unwrap().eval_with_host("
        let handled = 0;
        addEventListener('unhandledrejection', e => {
            e.preventDefault();
            queueMicrotask(() => handled++);
        });
        queueMicrotask(() => {});
    ", "test", &mut page.host).unwrap();
    page.microtask_checkpoint(&mut events);
    assert_eq!(page.js.as_ref().unwrap().budget().max_run_time, page.config.turn_time_budget);

    page.js.as_mut().unwrap().eval_with_host("
        Promise.reject(1);
        queueMicrotask(() => { while (true) {} });
        queueMicrotask(() => handled += 100);
    ", "test", &mut page.host).unwrap();
    page.microtask_checkpoint(&mut events);
    assert_eq!(page.host.js_errors, 1);
    assert!(!page.js.as_ref().unwrap().has_pending_microtasks());
    assert!(page.has_pending_rejections(), "the listener gets a fresh turn");
    page.microtask_checkpoint(&mut events);
    assert_eq!(page.js.as_mut().unwrap().get_global("handled"), JsValue::number(1.0));
    assert_eq!(page.host.js_errors, 1);
}

#[test]
fn every_evaluation_that_overruns_its_time_answers_with_that() {
    let config = crate::RuntimeConfig { script_ops_budget: 1 << 50, turn_time_budget: Some(Duration::from_millis(10)), ..Default::default() };
    let mut page = PageSession::with_transport(makepad_web_types::Size::new(400., 300.), config, makepad_web_net::MockTransport::default());
    for round in 0..2 {
        let mut events = Vec::new();
        page.eval_command(1, "while (true) {}", &mut events);
        assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. })
            if value.starts_with("Script aborted"))), "round {round}: {events:?}");
    }
}

#[test]
fn a_page_hears_once_that_overrunning_its_time_drops_its_jobs() {
    let config = crate::RuntimeConfig { turn_ops_budget: 1 << 50, turn_time_budget: Some(Duration::from_millis(10)), ..Default::default() };
    let mut page = PageSession::with_transport(makepad_web_types::Size::new(400., 300.), config, makepad_web_net::MockTransport::default());
    let mut events = Vec::new();
    for _ in 0..2 {
        page.js.as_mut().unwrap().eval_with_host("queueMicrotask(() => { while (true) {} }); queueMicrotask(() => {})", "test", &mut page.host).unwrap();
        page.microtask_checkpoint(&mut events);
    }
    events.append(&mut page.host.events_out);
    let told = |start: &str| events.iter().filter(|e| matches!(e,
        RuntimeEvent::Page(PageEvent::Console { message, .. }) if message.starts_with(start))).count();
    assert_eq!((told("Script aborted: execution budget exceeded (ran 0.01 s"), told("Promise reactions queued")), (2, 1));
}

#[test]
fn callback_releases_temporaries_and_runs_jobs_after_throwing() {
    use makepad_js::JsValue;
    use makepad_web_net::MockTransport;
    use makepad_web_types::Size;

    let mut page = PageSession::with_transport(Size::new(400., 300.), Default::default(), MockTransport::default());
    let js = page.js.as_mut().unwrap();
    let callback = js.eval_with_host("
        let steps = 0;
        function callback() {
            steps = 1;
            queueMicrotask(() => steps = steps * 10 + 2);
            throw 'from callback';
        }
        callback
    ", "test", &mut page.host).unwrap();
    let mut events = Vec::new();
    assert!(page.run_js_task(&mut events, |cx| cx.call(callback, JsValue::UNDEFINED, &[])));
    assert_eq!(page.host.js_errors, 1);
    assert_eq!(page.js.as_mut().unwrap().get_global("steps"), JsValue::number(12.));
    assert!(page.stats.js_ops > 0);
    let mark = page.script_entry(|cx| {
        let mark = cx.root_mark();
        cx.root(callback);
        Ok(mark)
    }).unwrap().unwrap();
    assert_eq!(page.script_entry(|cx| Ok(cx.root_mark())).unwrap().unwrap(), mark);
}
