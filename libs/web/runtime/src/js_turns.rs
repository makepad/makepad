//! The turn plumbing of a document: fuel, error reports, microtask checkpoints and console eval.
#![forbid(unsafe_code)]
use crate::js_host::{format_value, report_throw};
use crate::session::{Events, PageSession};
use crate::RuntimeEvent;
use makepad_js::JsException;
use makepad_web_types::PageEvent;

impl PageSession {
    pub(crate) fn set_fuel(&mut self, ops: u64) {
        self.host.inline_script_count = 0;
        if let Some(js) = &mut self.js {
            let mut budget = js.budget(); budget.ops_remaining = ops; js.set_budget(budget);
        }
    }
    pub(crate) fn record_ops(&mut self) {
        if let Some(js) = &self.js { self.stats.js_ops = self.stats.js_ops.saturating_add(js.last_ops_used()); }
    }
    pub(crate) fn report_error(&mut self, error: JsException) {
        self.report_script_error(error, "", 0, 0);
    }
    pub(crate) fn report_script_error(&mut self, error: JsException, filename: &str, lineno: u32, colno: u32) {
        let Some(js) = &mut self.js else { return };
        if let JsException::Thrown(e) = error {
            let formatted = js.with_context(Some(&mut self.host), |cx| {
                let mark = cx.root_mark(); cx.root(e);
                let result = if !filename.is_empty() || lineno > 0 {
                    crate::events_extra::report_exception_at(cx, e, filename, lineno, colno)
                } else {
                    report_throw(cx, e)
                };
                cx.root_reset(mark); result
            });
            self.record_ops();
            if formatted.is_ok() { return; }
        }
        self.host.discard_mutations();
        self.js.as_mut().unwrap().clear_microtasks();
        self.host.js_errors += 1;
        self.host.console(3, "Script aborted: execution budget exceeded".into());
    }

    /// A microtask checkpoint, then rejection reports; rejection listeners
    /// may queue more microtasks, so it repeats a bounded number of times.
    pub(crate) fn microtasks(&mut self, events: &mut Events) {
        let mut ran = false;
        for _ in 0..8 {
            self.queue_pending_mutations();
            let Some(js) = self.js.as_ref() else { return };
            let (jobs, rejections) = (js.has_pending_microtasks(), js.has_pending_rejections());
            if !jobs && !rejections { break; }
            ran = true;
            if jobs {
                self.set_fuel(self.config.turn_ops_budget);
                let result = self.js.as_mut().unwrap().run_microtasks_bounded(self.config.max_microtasks_per_turn,
                    Some(&mut self.host), report_throw);
                self.record_ops();
                if let Err(e) = result { self.report_error(e); }
            }
            if self.js.as_ref().is_some_and(|js| js.has_pending_rejections()) { self.report_promise_rejections(events); }
        }
        if ran { events.append(&mut self.host.events_out); }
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
                self.report_error(e);
                let message = self.host.events_out.last().and_then(|e| match e {
                    RuntimeEvent::Page(PageEvent::Console {message,..}) => Some(message.clone()), _ => None,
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
