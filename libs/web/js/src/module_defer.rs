//! Deferred module evaluation (`import defer` / `import.defer()`):
//! `IsModuleSCCEvaluated`, `GatherAsynchronousTransitiveDependencies`,
//! `ReadyForSyncExecution`, `EvaluateSync`, and `SafePerformPromiseAll`.

use crate::atom::Atom;
use crate::error::{JsException, JsResult};
use crate::module::{evaluate_linked, evaluate_module, ModuleId, ModuleStatus};
use crate::object::ObjectKind;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use ModuleStatus::*;

/// `IsModuleSCCEvaluated(module)` (TC39 import-defer).
pub(crate) fn is_module_scc_evaluated(vm: &Vm, m: ModuleId) -> bool {
    let rec = vm.module(m);
    if let Some(root) = rec.cycle_root {
        vm.module(root).status == Evaluated
    } else {
        rec.status == Evaluated
    }
}

/// `GatherAsynchronousTransitiveDependencies(module)` (TC39 import-defer).
pub(crate) fn gather_async_transitive_deps(vm: &Vm, m: ModuleId) -> Vec<ModuleId> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    // Depth first in request order: the next module to visit is on top.
    let mut todo = vec![m];
    while let Some(m) = todo.pop() {
        if !seen.insert(m) {
            continue;
        }
        let rec = vm.module(m);
        if rec.is_synthetic || rec.status == Evaluating || is_module_scc_evaluated(vm, m) {
            continue;
        }
        if rec.has_tla {
            out.push(m);
            continue;
        }
        todo.extend(rec.resolved_deps.iter().rev().flatten());
    }
    out
}

/// `ReadyForSyncExecution(module)` (TC39 import-defer).
pub(crate) fn ready_for_sync_execution(vm: &Vm, m: ModuleId) -> bool {
    let mut seen = HashSet::new();
    let mut todo = vec![m];
    while let Some(m) = todo.pop() {
        let rec = vm.module(m);
        if rec.is_synthetic || !seen.insert(m) || is_module_scc_evaluated(vm, m) {
            continue;
        }
        if rec.has_tla || matches!(rec.status, Evaluating | EvaluatingAsync) {
            return false;
        }
        todo.extend(rec.resolved_deps.iter().flatten());
    }
    true
}

/// `EnsureDeferredNamespaceEvaluation` / `EvaluateSync(module)` (TC39 import-defer).
pub(crate) fn evaluate_sync(cx: &mut JsContext<'_>, m: ModuleId) -> JsResult<()> {
    if cx.vm.module(m).is_synthetic {
        return Ok(());
    }
    if !is_module_scc_evaluated(cx.vm, m) && !ready_for_sync_execution(cx.vm, m) {
        return Err(cx.vm.type_error("Cannot synchronously evaluate deferred module"));
    }
    match cx.vm.module(m).status {
        Evaluated => {}
        Linked => evaluate_linked(cx, m)?,
        _ => return Err(cx.vm.type_error("Cannot synchronously evaluate deferred module")),
    }
    let root = cx.vm.module(m).cycle_root.unwrap_or(m);
    if let Some(err) = cx.vm.module(root).eval_error {
        return Err(JsException::Thrown(err));
    }
    Ok(())
}

/// Evaluates only the transitive async dependencies of `root` using an
/// internal `SafePerformPromiseAll` (never touching `Promise.prototype.then`).
/// Returns `Ok(None)` when there are no pending async dependencies.
pub(crate) fn evaluate_module_deferred(cx: &mut JsContext<'_>, root: ModuleId) -> JsResult<Option<ObjId>> {
    let deps = gather_async_transitive_deps(cx.vm, root);
    if deps.is_empty() {
        return Ok(None);
    }
    let mut promises = Vec::with_capacity(deps.len());
    for dep in deps {
        let p = evaluate_module(cx, dep)?;
        cx.root(JsValue::from_obj(p));
        promises.push(p);
    }
    let combined = cx.vm.pending_promise(cx.vm.realm.promise_proto);
    cx.root(JsValue::from_obj(combined));
    let remaining = Rc::new(Cell::new(promises.len()));
    let state = cx.vm.alloc_object(None, ObjectKind::Ordinary);
    cx.root(JsValue::from_obj(state));
    let rem_key = cx.vm.atoms.intern("r");
    let prom_key = cx.vm.atoms.intern("p");
    cx.vm.define_value(state, rem_key, JsValue::number(remaining.get() as f64), crate::object::PropFlags::DEFAULT);
    cx.vm.define_value(state, prom_key, JsValue::from_obj(combined), crate::object::PropFlags::DEFAULT);
    let ok_target = cx.vm.new_native_fn("", 1, safe_all_fulfilled, false);
    let err_target = cx.vm.new_native_fn("", 1, safe_all_rejected, false);
    for p in promises {
        let yes = cx.vm.helper(ObjectKind::new_bound_fn(ok_target, JsValue::from_obj(state), Vec::new()), 1);
        let no = cx.vm.helper(ObjectKind::new_bound_fn(err_target, JsValue::from_obj(state), Vec::new()), 1);
        cx.await_handlers(p, yes, Some(no));
    }
    Ok(Some(combined))
}

fn safe_all_fulfilled(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let state = this.as_obj().expect("safe_all state");
    let rem_key = cx.vm.atoms.intern("r");
    let prom_key = cx.vm.atoms.intern("p");
    let rem = match cx.vm.get_own(state, rem_key) {
        Some((crate::object::SlotValue::Data(v), _)) => v.as_number().unwrap_or(0.0) as usize,
        _ => 0,
    };
    if rem == 0 {
        return Ok(JsValue::UNDEFINED);
    }
    let next = rem - 1;
    cx.vm.define_value(state, rem_key, JsValue::number(next as f64), crate::object::PropFlags::DEFAULT);
    if next == 0 {
        if let Some((crate::object::SlotValue::Data(p), _)) = cx.vm.get_own(state, prom_key) {
            if let Some(pid) = p.as_obj() {
                cx.vm.settle(pid, Ok(JsValue::UNDEFINED));
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn safe_all_rejected(cx: &mut JsContext<'_>, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let state = this.as_obj().expect("safe_all state");
    let rem_key = cx.vm.atoms.intern("r");
    let prom_key = cx.vm.atoms.intern("p");
    cx.vm.define_value(state, rem_key, JsValue::number(0.0), crate::object::PropFlags::DEFAULT);
    if let Some((crate::object::SlotValue::Data(p), _)) = cx.vm.get_own(state, prom_key) {
        if let Some(pid) = p.as_obj() {
            cx.vm.settle(pid, Err(a.first().copied().unwrap_or(JsValue::UNDEFINED)));
        }
    }
    Ok(JsValue::UNDEFINED)
}

/// `IsSymbolLikeNamespaceKey(P, O)` (TC39 import-defer).
#[inline]
pub(crate) fn is_symbol_like(vm: &Vm, key: Atom, deferred: bool) -> bool {
    vm.atoms.is_symbol(key) || (deferred && key == Atom::THEN)
}

/// Triggers deferred module sync evaluation when `obj` is a deferred namespace.
pub(crate) fn ensure_ns_exports(cx: &mut JsContext<'_>, obj: ObjId) -> JsResult<()> {
    let (m, deferred) = match &cx.vm.heap.obj(obj).kind {
        ObjectKind::ModuleNamespace(ns) => (ns.module, ns.deferred),
        _ => return Ok(()),
    };
    if deferred {
        evaluate_sync(cx, m)?;
    }
    Ok(())
}
