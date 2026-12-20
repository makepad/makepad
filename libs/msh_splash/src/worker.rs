use crate::{convert::{self, Conversion}, SplashEngine};
use makepad_msh_core::{EvalErr, MshValue, ParseDiag, Span, SplashEvalCtx};
use makepad_script::{
    policy::ScriptVmPolicy, syntax::{self, Kind}, ScriptEvalReq, ScriptModView, ScriptObjectRef,
    ScriptValue, ScriptVm, ScriptVmBase, ScriptVmHost, EVAL_ADD,
};
use std::{borrow::Cow, cell::RefCell, sync::{Arc, Weak, atomic::{AtomicBool, Ordering}}};

// Import row fields for `size > 1MiB`. Terminate both imports explicitly
// since a leading | in a closure can also continue a bitwise expression.
const ROW_PREFIX: &str = "fn(row, env) {\nuse env.*;\nuse row.*;\n";

fn row_source(expr: &str) -> String {
    format!("{ROW_PREFIX}{expr}\n}}")
}

fn module(code: &str) -> ScriptModView<'_> {
    ScriptModView { file: "msh.splash", code, ..ScriptModView::empty() }
}

struct RowProgram {
    owner: Weak<()>,
    source: Weak<str>,
    function: ScriptObjectRef,
    base: Box<ScriptVmBase>,
}

// Worker-local since the interpreter owns thread-affine roots. Keep one
// compiled predicate, keyed by both the session and the admitted expression.
thread_local! {
    static LAST_ROW: RefCell<Option<RowProgram>> = const { RefCell::new(None) };
}

impl Drop for SplashEngine {
    fn drop(&mut self) {
        let owner = Arc::downgrade(&self.identity);
        let _ = LAST_ROW.try_with(|slot| {
            if slot.borrow().as_ref().is_some_and(|p| p.owner.ptr_eq(&owner)) {
                slot.take();
            }
        });
    }
}

fn reusable(src: &str, engine: &SplashEngine) -> bool {
    let Ok(node) = syntax::parse_value_with(src, &engine.units) else { return false };
    let mut pending = vec![&node];
    while let Some(node) = pending.pop() {
        // Calls and writes may touch mutable module state. Such expressions
        // get a fresh VM just like a whole program.
        match &node.kind {
            Kind::Number(_) | Kind::Str(_) | Kind::Ident(_) | Kind::Member { .. } |
            Kind::Index { .. } | Kind::Unary { .. } | Kind::Chain { .. } |
            Kind::Paren { .. } | Kind::Fn { name: None, .. } => pending.extend(node.children()),
            _ => return false,
        }
    }
    true
}

struct Running<'a>(&'a SplashEngine);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.active.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

impl SplashEngine {
    fn register(&self, vm: &ScriptVm) -> Result<Running<'_>, EvalErr> {
        let interrupt = vm.bx.interrupt_handle();
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.is_some() { return Err(EvalErr("Splash worker is busy".into())); }
        *active = Some(interrupt);
        Ok(Running(self))
    }

    fn worker<'a>(&self, host: &'a mut ScriptVmHost) -> ScriptVm<'a> {
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        let mut policy = ScriptVmPolicy::untrusted();
        policy.fuel = Some(self.limits.instructions);
        vm.bx.set_policy(policy).expect("a new VM accepts its policy");
        vm.set_unit_table(&self.units);
        vm
    }

    /// EVAL_ADD under finite admission limits compiles without entering the
    /// program. In particular, checking an island cannot execute its calls.
    pub(super) fn admit(&self, source: &str, span: Span, expression: bool) -> Result<(), ParseDiag> {
        let src = if expression { Cow::Owned(row_source(source)) } else { Cow::Borrowed(source) };
        let mut host = ScriptVmHost::new((), ());
        let mut vm = self.worker(&mut host);
        let mut req = ScriptEvalReq::new(EVAL_ADD, module(&src));
        let (value, report) = vm.eval_bounded(&self.limits, |vm| vm.vm_eval(&mut req));
        if let Some(error) = vm.take_error_records().first() {
            // Splash locations count characters in the wrapped source.
            let span = error.loc().and_then(|loc| {
                let prefix = if expression { ROW_PREFIX.len() } else { 0 };
                let line: usize = src.split_inclusive('\n').take(loc.line as usize).map(str::len).sum();
                let rest = &src[line..];
                let col = rest.char_indices().nth(loc.col as usize).map_or(rest.len(), |(i, _)| i);
                let at = (line + col).checked_sub(prefix)?.min(source.len());
                let width = source[at..].chars().next().map_or(0, char::len_utf8);
                Some(Span::new(span.start + at, span.start + at + width))
            }).unwrap_or(span);
            return Err(if error.message().contains("end of input") {
                ParseDiag::incomplete(span, error.message())
            } else {
                ParseDiag::new(span, error.message())
            });
        }
        if let Some(limit) = report.limit() {
            return Err(ParseDiag::new(span, limit));
        }
        if value.is_err() {
            return Err(ParseDiag::new(span, "Splash admission failed"));
        }
        Ok(())
    }

    pub(super) fn run(&self, source: &Arc<str>, row: Option<&MshValue>, env: &SplashEvalCtx, cancel: &AtomicBool)
        -> Result<MshValue, EvalErr>
    {
        if cancel.load(Ordering::Acquire) { return Err(EvalErr("cancelled".into())); }
        let owner = Arc::downgrade(&self.identity);
        let key = Arc::downgrade(source);
        let cached = LAST_ROW.with(|slot| slot.take())
            .filter(|p| row.is_some() && p.owner.ptr_eq(&owner) && p.source.ptr_eq(&key));
        let mut host = ScriptVmHost::new((), ());
        let (mut vm, mut function) = if let Some(p) = cached {
            (ScriptVm { host: host.host_context(), bx: p.base }, Some(p.function))
        } else {
            (self.worker(&mut host), None)
        };
        let running = self.register(&vm)?;
        if cancel.load(Ordering::Acquire) { return Err(EvalErr("cancelled".into())); }

        let mut convert = Conversion {
            cancel,
            remaining: self.limits.heap_bytes,
            depth: self.limits.native_depth.min(64),
        };
        let mut cache = function.is_some();
        let (result, report) = vm.eval_bounded(&self.limits, |vm| -> Result<ScriptValue, EvalErr> {
            let Some(row) = row else {
                for (key, value) in &env.vars {
                    let v = convert.input(vm, value)?;
                    vm.set_injected_global(convert::name(key)?, v);
                }
                return Ok(vm.eval_transient_view(&module(source)));
            };
            if function.is_none() {
                let wrapper = vm.eval_transient_view(&module(&row_source(source)));
                let Some(obj) = wrapper.as_object().filter(|o| vm.is_fn(*o)) else {
                    return Err(EvalErr("could not load Splash expression".into()));
                };
                cache = Arc::strong_count(source) > 1 && reusable(source, self);
                if cache { vm.freeze_document(&[wrapper]); }
                function = Some(vm.new_object_ref(obj));
            }
            let row = convert.input(vm, row)?;
            let vars = vm.new_object();
            for (key, value) in &env.vars {
                let v = convert.input(vm, value)?;
                vm.set_value_def(vars, convert::name(key)?, v);
            }
            let f = function.as_ref().unwrap().as_object();
            let result = vm.call(f.into(), &[row, vars.into()]);
            if result.as_object().is_some_and(|o| vm.is_fn(o)) {
                return Ok(vm.call(result, &[row]));
            }
            Ok(result)
        });
        drop(running);
        if cancel.load(Ordering::Acquire) { return Err(EvalErr("cancelled".into())); }
        if vm.bx.interrupt_handle().is_interrupted() { return Err(EvalErr("Splash interrupted".into())); }
        if let Some(limit) = report.limit() { return Err(EvalErr(limit.to_owned())); }
        if let Some(error) = vm.take_errors().into_iter().next() { return Err(EvalErr(error)); }
        if let Some(reason) = vm.bx.poisoned() { return Err(EvalErr(reason.to_string())); }
        let result = result?;
        if result.is_err() { return Err(EvalErr("Splash evaluation failed".into())); }
        let value = convert.output(vm.heap(), result)?;
        if let Some(function) = function.filter(|_| cache) {
            vm.bx.gc_if_needed();
            LAST_ROW.with(|slot| slot.replace(Some(RowProgram { owner, source: key, function, base: vm.bx })));
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_msh_core::SplashFrontEnd;
    use makepad_script::{LiveId, NIL};

    #[test]
    fn published_interrupt_reaches_a_running_vm_without_waiting_for_fuel() {
        let engine = Arc::new(SplashEngine::new());
        let mut host = ScriptVmHost::new((), ());
        let mut vm = engine.worker(&mut host);
        let probe = vm.new_module(LiveId::from_str("probe"));
        let stop = engine.clone();
        vm.add_method(probe, LiveId::from_str("stop"), &[], move |_, _| {
            stop.interrupt();
            NIL
        });
        let roots = vm.heap().root_counts();
        let running = engine.register(&vm).unwrap();
        let (v, report) = vm.eval_bounded(&engine.limits, |vm| {
            vm.eval_transient_view(&module("mod.probe.stop()\nwhile true {}"))
        });
        drop(running);
        assert!(v.is_err());
        assert!(report.instructions < engine.limits.instructions);
        assert!(vm.bx.interrupt_handle().is_interrupted());
        assert!(vm.take_errors().iter().any(|e| e.contains("interrupted")));
        assert!(engine.active.lock().unwrap().is_none());
        assert_eq!(roots, vm.heap().root_counts());
    }

    #[test]
    fn cached_predicate_retains_only_its_compiled_function() {
        let engine = SplashEngine::new();
        let text = "|r| r.size > 1MiB";
        let expr = engine.check_expression(text, Span::new(0, text.len())).unwrap();
        let mut before = None;
        for i in 0..48 {
            let input = MshValue::Record(vec![("size".into(), MshValue::U64(1048576 + i))].into());
            let pass = engine.eval_predicate(expr.clone(), &input, &SplashEvalCtx::default(), &AtomicBool::new(false)).unwrap();
            assert_eq!(pass, i > 0);
            let counts = LAST_ROW.with(|slot| {
                let cache = slot.borrow();
                let base = &cache.as_ref().unwrap().base;
                (base.heap_ref().root_counts(), base.body_count())
            });
            assert_eq!(counts, *before.get_or_insert(counts));
        }
        drop(engine);
        LAST_ROW.with(|slot| assert!(slot.borrow().is_none()));
    }
}
