//! Runs Test262 cases: one fresh realm per case and mode, the harness
//! preludes, the module fixture graph, phase-exact negative grading, and a
//! pool of worker threads whose results land in case order.

use super::harness::{self, Test262Host};
use super::loader::{self, LoadError, ModuleLoader};
use super::{Test262Case, Test262CaseResult, Test262Flag, Test262Outcome, Test262Report, Test262RunConfig};
use crate::bytecode::JsBudget;
use crate::error::JsException;
use crate::{EvalPhase, JsRuntime, VmTemplate};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Worker stack: the parser and compiler recurse over deeply nested source.
const WORKER_STACK_BYTES: usize = 32 * 1024 * 1024;

/// How one mode of a case ran.
enum Exec {
    Completed,
    Threw { phase: EvalPhase, name: Option<String>, desc: String },
    Timeout(String),
}

/// One mode's verdict; `Error` is a harness or runner fault, not the engine's.
enum Verdict {
    Pass,
    Fail(String),
    Timeout(String),
    Error(String),
}

struct RunCtx<'a> {
    config: &'a Test262RunConfig,
    fixtures: &'a Arc<HashMap<String, String>>,
    disk_harness: &'a HashMap<String, String>,
    root: Option<PathBuf>,
}

/// Per-worker reusable snapshots cloned into isolated `JsRuntime` instances per
/// test mode (`Slice 7a`), avoiding repeated builtins + `assert.js` + `sta.js` setup.
#[derive(Default)]
struct WorkerTemplates {
    raw_plain: Option<VmTemplate>,
    std_harness: Option<VmTemplate>,
    async_harness: Option<VmTemplate>,
}

fn harness_source<'a>(ctx: &'a RunCtx<'_>, name: &str) -> Option<&'a str> {
    ctx.disk_harness.get(name).map(String::as_str).or_else(|| harness::builtin_harness(name))
}

fn build_harness_template(ctx: &RunCtx<'_>, budget: JsBudget, is_async: bool) -> Option<VmTemplate> {
    let mut rt = JsRuntime::with_budget(budget);
    harness::install_test262_host_for(&mut rt, is_async, false);
    let mut host = Test262Host::default();
    for name in ["assert.js", "sta.js"] {
        let src = harness_source(ctx, name)?;
        rt.eval_with_host(src, name, &mut host).ok()?;
    }
    rt.collect_garbage(None);
    rt.capture_template()
}

fn phase_name(p: EvalPhase) -> &'static str {
    match p {
        EvalPhase::Parse => "parse",
        EvalPhase::Resolution => "resolution",
        EvalPhase::Runtime => "runtime",
    }
}

fn threw(rt: &mut JsRuntime, phase: EvalPhase, e: JsException) -> Exec {
    match e {
        JsException::BudgetExceeded => Exec::Timeout(format!("budget exceeded ({})", phase_name(phase))),
        JsException::Thrown(_) => {
            let name = rt.exception_error_name(&e);
            let desc = rt.describe_exception(&e);
            Exec::Threw { phase, name, desc }
        }
    }
}

/// Compiles the case as a module with its relative fixture graph, links and
/// evaluates it, and watches its evaluation promise. `Err` is a runner
/// fault (a missing fixture, a runaway graph).
fn exec_module(rt: &mut JsRuntime, host: &mut Test262Host, case: &Test262Case) -> Result<Exec, String> {
    let loaded = rt.with_context(Some(&mut *host), |cx| Ok(loader::load_graph(cx, &case.id, Some(&case.source))));
    let root = match loaded {
        Ok(Ok(m)) => m,
        Ok(Err(LoadError::Parse(e))) => return Ok(threw(rt, EvalPhase::Parse, e)),
        // A dependency that does not parse fails the graph's loading.
        Ok(Err(LoadError::Thrown(e))) => return Ok(threw(rt, EvalPhase::Resolution, e)),
        Ok(Err(LoadError::Fault(msg))) => return Err(msg),
        Err(e) => return Ok(threw(rt, EvalPhase::Resolution, e)),
    };
    if let Err(e) = rt.link_module(root, Some(host)) {
        return Ok(threw(rt, EvalPhase::Resolution, e));
    }
    let promise = match rt.evaluate_module(root, Some(host)) {
        Ok(p) => p,
        Err(e) => return Ok(threw(rt, EvalPhase::Runtime, e)),
    };
    let ok = rt.register_native_fn("", 1, harness::module_fulfilled);
    let err = rt.register_native_fn("", 1, harness::module_rejected);
    rt.observe_promise(promise, ok, err);
    Ok(Exec::Completed)
}

fn harness_files(case: &Test262Case) -> Vec<String> {
    let mut names: Vec<String> = vec!["assert.js".into(), "sta.js".into()];
    if case.meta.has_flag(Test262Flag::Async) {
        names.push("doneprintHandle.js".into());
    }
    for inc in &case.meta.includes {
        if !names.contains(inc) {
            names.push(inc.clone());
        }
    }
    names
}

/// Runs one mode (`strict` prepends the directive) of `case` in a new realm.
fn run_mode(case: &Test262Case, strict: bool, ctx: &RunCtx<'_>, templates: &mut WorkerTemplates) -> Verdict {
    let config = ctx.config;
    let budget = JsBudget {
        ops_remaining: config.ops_budget,
        max_run_time: None,
        max_call_depth: config.max_call_depth,
        max_heap_bytes: config.max_heap_bytes,
        max_regex_steps: config.max_regex_steps,
        enable_shared_array_buffer: true,
        ..JsBudget::default()
    };
    let meta = &case.meta;
    let is_raw = meta.has_flag(Test262Flag::Raw);
    let is_async = meta.has_flag(Test262Flag::Async);
    let uses_agent = meta.includes.iter().any(|inc| inc == "atomicsHelper.js") || case.source.contains("$262.agent");
    let can_block = !meta.has_flag(Test262Flag::CanBlockIsFalse) && (meta.has_flag(Test262Flag::CanBlockIsTrue) || uses_agent);
    let mut prelude_loaded = false;
    let mut rt = if !uses_agent {
        if is_raw && !is_async {
            let tmpl = templates.raw_plain.get_or_insert_with(|| {
                let mut r = JsRuntime::with_budget(budget);
                harness::install_test262_host_for(&mut r, false, false);
                r.capture_template().expect("raw test262 template")
            });
            JsRuntime::from_template(tmpl, budget)
        } else if !is_raw && !is_async {
            if templates.std_harness.is_none() {
                templates.std_harness = build_harness_template(ctx, budget, false);
            }
            if let Some(tmpl) = templates.std_harness.as_ref() {
                prelude_loaded = true;
                JsRuntime::from_template(tmpl, budget)
            } else {
                let mut r = JsRuntime::with_budget(budget);
                harness::install_test262_host_for(&mut r, false, false);
                r
            }
        } else if !is_raw && is_async {
            if templates.async_harness.is_none() {
                templates.async_harness = build_harness_template(ctx, budget, true);
            }
            if let Some(tmpl) = templates.async_harness.as_ref() {
                prelude_loaded = true;
                JsRuntime::from_template(tmpl, budget)
            } else {
                let mut r = JsRuntime::with_budget(budget);
                harness::install_test262_host_for(&mut r, true, false);
                r
            }
        } else {
            let mut r = JsRuntime::with_budget(budget);
            harness::install_test262_host_for(&mut r, is_async, false);
            r
        }
    } else {
        let mut r = JsRuntime::with_budget(budget);
        harness::install_test262_host_for(&mut r, is_async, true);
        r
    };
    rt.set_jit_backend(config.jit_backend.clone());
    rt.set_can_block(can_block);
    let agent = if uses_agent {
        let st = super::agent::AgentState::new(budget, config.max_microtasks);
        rt.vm.wait_cancel = Some(Arc::clone(&st.cluster.cancel));
        Some(st)
    } else {
        None
    };
    let loader = ModuleLoader { case_id: case.id.clone(), root: ctx.root.clone(), fixtures: ctx.fixtures.clone(), ..Default::default() };
    let mut host = Test262Host { loader, agent, ..Default::default() };
    rt.set_module_hooks(Some(loader::hooks()));
    rt.set_typed_import_hook(Some(loader::typed_import));
    rt.set_deferred_import_hook(Some(loader::deferred_import));
    rt.set_source_import_hook(Some(loader::source_import));
    if !is_raw {
        for name in harness_files(case) {
            if prelude_loaded && matches!(name.as_str(), "assert.js" | "sta.js" | "doneprintHandle.js") {
                continue;
            }
            let Some(src) = harness_source(ctx, &name) else {
                return Verdict::Error(format!("harness file {name} is not available"));
            };
            if let Err(e) = rt.eval_with_host(src, &name, &mut host) {
                if matches!(e, JsException::BudgetExceeded) {
                    return Verdict::Timeout(format!("budget exceeded in harness {name}"));
                }
                return Verdict::Error(format!("harness {name} failed: {}", rt.describe_exception(&e)));
            }
        }
    }
    let is_module = meta.has_flag(Test262Flag::Module);
    let mut exec = if is_module {
        match exec_module(&mut rt, &mut host, case) {
            Ok(x) => x,
            Err(msg) => return Verdict::Error(msg),
        }
    } else {
        let src = if strict { format!("\"use strict\";\n{}", case.source) } else { case.source.clone() };
        match rt.eval_phased_inner(&src, &case.id, Some(&mut host)) {
            Ok(_) => Exec::Completed,
            Err((phase, e)) => threw(&mut rt, phase, e),
        }
    };
    if matches!(exec, Exec::Completed) {
        let loop_start = Instant::now();
        let is_async = meta.has_flag(Test262Flag::Async);
        loop {
            let drained = rt.run_microtasks_bounded(config.max_microtasks, Some(&mut host), |cx, v| {
                let text = harness::describe(cx, v);
                if let Some(h) = harness::host(cx) {
                    h.job_errors.push(text);
                }
                Ok(())
            });
            match drained {
                Err(JsException::BudgetExceeded) => {
                    exec = Exec::Timeout("budget exceeded in microtasks".into());
                    break;
                }
                Err(e) => {
                    exec = threw(&mut rt, EvalPhase::Runtime, e);
                    break;
                }
                Ok(_) => {}
            }
            if rt.poll_async_waiters() {
                continue;
            }
            if !is_async || host.done_calls > 0 || !host.job_errors.is_empty() {
                break;
            }
            let due = host.agent.as_mut().map_or_else(Vec::new, |a| a.pop_due_timers());
            if !due.is_empty() {
                for cb in due {
                    rt.vm.fuel = rt.vm.budget.ops_remaining;
                    match rt.with_context(Some(&mut host), |cx| cx.call(cb, crate::value::JsValue::UNDEFINED, &[])) {
                        Ok(_) => {}
                        Err(JsException::BudgetExceeded) => {
                            exec = Exec::Timeout("budget exceeded in timer".into());
                            break;
                        }
                        Err(e) => {
                            exec = threw(&mut rt, EvalPhase::Runtime, e);
                            break;
                        }
                    }
                }
                if !matches!(exec, Exec::Completed) {
                    break;
                }
                continue;
            }
            let has_waiters = rt.has_pending_atomic_waiters();
            let has_timers = host.agent.as_ref().is_some_and(|a| a.has_timers());
            if !has_waiters && !has_timers {
                break;
            }
            if loop_start.elapsed() > super::agent::MAX_EVENT_LOOP_WALL {
                exec = Exec::Timeout("async agent event loop timed out".into());
                break;
            }
            let next_dl = [
                rt.vm.next_atomic_waiter_deadline(),
                host.agent.as_ref().and_then(|a| a.next_timer_deadline()),
            ]
            .into_iter()
            .flatten()
            .min();
            let wait = next_dl.map_or(std::time::Duration::from_millis(2), |dl| {
                dl.saturating_duration_since(Instant::now()).min(std::time::Duration::from_millis(2))
            });
            std::thread::sleep(wait.max(std::time::Duration::from_micros(200)));
        }
    }
    if let Some(agent) = host.agent.as_mut() {
        agent.shutdown();
    }
    if is_module && matches!(exec, Exec::Completed) {
        exec = match host.module_settled.take() {
            Some(Ok(())) => Exec::Completed,
            Some(Err((name, desc))) => Exec::Threw { phase: EvalPhase::Runtime, name, desc },
            None => Exec::Threw { phase: EvalPhase::Runtime, name: None, desc: "module evaluation never settled".into() },
        };
    }
    grade(case, exec, &host)
}

fn grade(case: &Test262Case, exec: Exec, host: &Test262Host) -> Verdict {
    if let Exec::Timeout(msg) = exec {
        return Verdict::Timeout(msg);
    }
    if let Some(neg) = &case.meta.negative {
        return match exec {
            Exec::Threw { phase, ref name, .. } if phase == neg.phase && name.as_deref() == Some(neg.error_type.as_str()) => {
                Verdict::Pass
            }
            Exec::Threw { phase, name, desc } => Verdict::Fail(format!(
                "expected {} {} but got {} {}: {desc}",
                phase_name(neg.phase),
                neg.error_type,
                phase_name(phase),
                name.as_deref().unwrap_or("non-error value"),
            )),
            _ => Verdict::Fail(format!("expected {} {} but the test completed", phase_name(neg.phase), neg.error_type)),
        };
    }
    if let Exec::Threw { phase, desc, .. } = exec {
        return Verdict::Fail(format!("{} error: {desc}", phase_name(phase)));
    }
    if let Some(e) = host.job_errors.first() {
        return Verdict::Fail(format!("a microtask threw: {e}"));
    }
    if case.meta.has_flag(Test262Flag::Async) {
        return match (host.done_calls, &host.done_error) {
            (1, None) => Verdict::Pass,
            (0, _) => Verdict::Fail("$DONE was never called".into()),
            (1, Some(e)) => Verdict::Fail(format!("$DONE called with an error: {e}")),
            (n, _) => Verdict::Fail(format!("$DONE called {n} times")),
        };
    }
    Verdict::Pass
}

/// The modes a case runs in: `(label, strict)`.
fn modes(case: &Test262Case) -> Vec<(&'static str, bool)> {
    let m = &case.meta;
    if m.has_flag(Test262Flag::Module) || m.has_flag(Test262Flag::Raw) || m.has_flag(Test262Flag::NoStrict) {
        vec![("", false)]
    } else if m.has_flag(Test262Flag::OnlyStrict) {
        vec![("strict", true)]
    } else {
        vec![("sloppy", false), ("strict", true)]
    }
}

fn run_case(case: &Test262Case, ctx: &RunCtx<'_>, templates: &mut WorkerTemplates) -> Test262CaseResult {
    let start = Instant::now();
    let result = |outcome, detail: String| Test262CaseResult {
        id: case.id.clone(),
        category: case.category.clone(),
        outcome,
        elapsed_us: start.elapsed().as_micros() as u64,
        detail,
    };
    if let Some(reason) = &case.skip_reason {
        return result(Test262Outcome::Skip, reason.clone());
    }
    // Error outranks timeout, which outranks failure.
    let mut worst: Option<(u8, Test262Outcome, String)> = None;
    for (label, strict) in modes(case) {
        let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_mode(case, strict, ctx, templates)))
            .unwrap_or_else(|p| {
                let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()));
                Verdict::Error(format!("engine panic: {}", msg.unwrap_or_default()))
            });
        let (rank, outcome, detail) = match verdict {
            Verdict::Pass => continue,
            Verdict::Fail(d) => (1, Test262Outcome::Fail, d),
            Verdict::Timeout(d) => (2, Test262Outcome::Timeout, d),
            Verdict::Error(d) => (3, Test262Outcome::Error, d),
        };
        let detail = if label.is_empty() { detail } else { format!("[{label}] {detail}") };
        if worst.as_ref().is_none_or(|w| rank > w.0) {
            worst = Some((rank, outcome, detail));
        }
    }
    match worst {
        None => result(Test262Outcome::Pass, String::new()),
        Some((_, outcome, detail)) => result(outcome, detail),
    }
}

/// The cases `config`'s filters keep, in order.
fn select<'a>(cases: &'a [Test262Case], config: &Test262RunConfig) -> Vec<&'a Test262Case> {
    let mut picked: Vec<&Test262Case> = cases
        .iter()
        .filter(|c| config.category_filter.as_deref().is_none_or(|f| c.category.starts_with(f)))
        .filter(|c| config.name_filter.as_deref().is_none_or(|f| c.id.contains(f)))
        .collect();
    if let Some(n) = config.max_tests {
        picked.truncate(n);
    }
    picked
}

/// Runs `cases` on `config.threads` workers, each case in fresh realms.
/// `fixtures` holds virtual module fixtures keyed by their resolved id.
pub fn run_test262_cases(cases: &[Test262Case], fixtures: Arc<HashMap<String, String>>, config: &Test262RunConfig) -> Test262Report {
    let start = Instant::now();
    let picked = select(cases, config);
    let root = config.test262_root.clone();
    let mut harness_names: Vec<String> = Vec::new();
    for c in &picked {
        for n in harness_files(c) {
            if !harness_names.contains(&n) {
                harness_names.push(n);
            }
        }
    }
    let disk_harness = Arc::new(root.as_deref().map(|r| harness::load_disk_harness(r, &harness_names)).unwrap_or_default());
    let ctx = RunCtx { config, fixtures: &fixtures, disk_harness: &disk_harness, root };
    let next = AtomicUsize::new(0);
    let workers = config.threads.max(1).min(picked.len().max(1));
    let mut slots: Vec<Option<Test262CaseResult>> = vec![None; picked.len()];
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                std::thread::Builder::new()
                    .stack_size(WORKER_STACK_BYTES)
                    .spawn_scoped(s, || {
                        let mut done = Vec::new();
                        let mut templates = WorkerTemplates::default();
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some(case) = picked.get(i) else { break };
                            done.push((i, run_case(case, &ctx, &mut templates)));
                        }
                        done
                    })
                    .expect("spawn test262 worker")
            })
            .collect();
        for h in handles {
            for (i, r) in h.join().unwrap_or_default() {
                slots[i] = Some(r);
            }
        }
    });
    let results = slots
        .into_iter()
        .zip(&picked)
        .map(|(r, c)| {
            r.unwrap_or_else(|| Test262CaseResult {
                id: c.id.clone(),
                category: c.category.clone(),
                outcome: Test262Outcome::Error,
                elapsed_us: 0,
                detail: "worker thread died".into(),
            })
        })
        .collect();
    Test262Report::from_results(results, start.elapsed().as_millis() as u64)
}

/// Runs the built-in Test262-format corpus.
pub fn run_builtin_corpus(config: &Test262RunConfig) -> Test262Report {
    let corpus = super::builtin_corpus();
    run_test262_cases(&corpus.cases, Arc::new(corpus.fixtures), config)
}

/// Every case of an official checkout under `root/test[/subdir]`.
pub fn discover(root: &Path, subdir: Option<&str>, config: &Test262RunConfig) -> std::io::Result<Vec<Test262Case>> {
    super::frontmatter::discover_test262_dir(root, subdir, config.skip_unsupported_features)
}
