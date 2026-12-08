//! The Test262 host's module loader: the fixture graph of a module test,
//! and `import()`, whose modules load from the same fixtures (the virtual
//! ones of the built-in corpus, or the files of an official checkout).

use super::harness;
use crate::error::{JsException, JsResult};
use crate::module::{self, ModuleHooks, ModuleId, ModuleType};
use crate::object::ObjectKind;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, NativeCallback};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Modules one test may load: its own graph is small, so a bigger one is a
/// runaway fixture.
const MAX_MODULES_PER_TEST: usize = 64;

/// Where one test realm's modules come from, and the ones it has loaded.
#[derive(Default)]
pub struct ModuleLoader {
    /// The id of the running case: what a script's `import()` is relative to.
    pub case_id: String,
    /// An official checkout (the folder holding `test/`).
    pub root: Option<PathBuf>,
    /// Virtual fixtures keyed by resolved id.
    pub fixtures: Arc<HashMap<String, String>>,
    /// Loaded modules by resolved id: a module is compiled once per realm.
    pub modules: HashMap<String, ModuleId>,
}

impl ModuleLoader {
    /// The source of the module with resolved id `key`.
    pub fn source(&self, key: &str) -> Option<String> {
        String::from_utf8(self.bytes(key)?).ok()
    }

    /// The bytes of the fixture with resolved id `key`.
    pub fn bytes(&self, key: &str) -> Option<Vec<u8>> {
        if let Some(src) = self.fixtures.get(key) {
            return Some(src.clone().into_bytes());
        }
        let test_root = self.root.as_ref()?.join("test");
        let path = test_root.join(key).canonicalize().ok()?;
        // A symlink must not lead a fixture out of the checkout.
        if !path.starts_with(test_root.canonicalize().ok()?) {
            return None;
        }
        std::fs::read(path).ok()
    }
}

/// The key of the module `key` names when imported as `kind`: a resource's
/// text and its bytes are modules of their own, isolated per realm.
fn module_key(realm: u16, key: &str, kind: ModuleType) -> String {
    let base = match kind {
        ModuleType::JavaScript => key.to_string(),
        ModuleType::Json => format!("{key} (json)"),
        ModuleType::Text => format!("{key} (text)"),
        ModuleType::Bytes => format!("{key} (bytes)"),
    };
    if realm == 0 { base } else { format!("r{realm}:{base}") }
}

/// `spec` resolved against the folder of `referrer` (both `/`-separated
/// ids relative to the test root). `None` for a bare specifier or a path
/// that climbs out of the root.
pub fn resolve_specifier(referrer: &str, spec: &str) -> Option<String> {
    if !spec.starts_with("./") && !spec.starts_with("../") {
        return None;
    }
    let mut parts: Vec<&str> = referrer.split('/').collect();
    parts.pop();
    for seg in spec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

/// Why a module graph did not load.
pub enum LoadError {
    /// The requested module itself does not parse.
    Parse(JsException),
    /// A module it depends on does not parse.
    Thrown(JsException),
    /// A runner fault: a missing fixture, a runaway graph.
    Fault(String),
}

fn loader<'a>(cx: &'a mut JsContext<'_>) -> Result<&'a mut ModuleLoader, LoadError> {
    harness::host(cx).map(|h| &mut h.loader).ok_or_else(|| LoadError::Fault("no Test262 host".into()))
}

/// Compiles the module with resolved id `key` and every module it
/// requests, wiring each request to its module. A module already loaded
/// in this realm is reused. On failure the realm keeps none of the new
/// modules' ids.
pub fn load_graph(cx: &mut JsContext<'_>, key: &str, source: Option<&str>) -> Result<ModuleId, LoadError> {
    load_typed(cx, key, source, ModuleType::JavaScript)
}

fn load_typed(cx: &mut JsContext<'_>, key: &str, source: Option<&str>, kind: ModuleType) -> Result<ModuleId, LoadError> {
    let realm = cx.vm.current_realm.0;
    if let Some(&m) = loader(cx)?.modules.get(&module_key(realm, key, kind)) {
        return Ok(m);
    }
    let mut added: Vec<String> = Vec::new();
    let result = load_new(cx, key, source, kind, &mut added);
    if result.is_err() {
        if let Ok(l) = loader(cx) {
            for k in &added {
                l.modules.remove(k);
            }
        }
    }
    result
}

fn load_new(
    cx: &mut JsContext<'_>, key: &str, source: Option<&str>, kind: ModuleType, added: &mut Vec<String>,
) -> Result<ModuleId, LoadError> {
    let compile = |cx: &mut JsContext<'_>, key: &str, source: Option<&str>, kind: ModuleType, added: &mut Vec<String>| -> Result<ModuleId, LoadError> {
        let l = loader(cx)?;
        if l.modules.len() >= MAX_MODULES_PER_TEST {
            return Err(LoadError::Fault(format!("module graph passes {MAX_MODULES_PER_TEST} modules")));
        }
        let missing = || LoadError::Fault(format!("missing module fixture {key}"));
        let m = match (kind, source) {
            (ModuleType::JavaScript, Some(src)) => crate::compile_module_in(cx.vm, src, key),
            (ModuleType::JavaScript, None) => {
                let src = l.source(key).ok_or_else(missing)?;
                crate::compile_module_in(cx.vm, &src, key)
            }
            (ModuleType::Json, _) => {
                let src = l.source(key).ok_or_else(missing)?;
                module::json_module(cx, key, &src)
            }
            (ModuleType::Text, _) => {
                let text = String::from_utf8_lossy(&l.bytes(key).ok_or_else(missing)?).into_owned();
                cx.vm.check_string_len(text.len()).map_err(LoadError::Thrown)?;
                let value = cx.vm.new_string(&text);
                module::default_export_module(cx.vm, key, value)
            }
            (ModuleType::Bytes, _) => {
                let bytes = l.bytes(key).ok_or_else(missing)?;
                let value = cx.vm.immutable_bytes(bytes).map_err(LoadError::Thrown)?;
                module::default_export_module(cx.vm, key, value)
            }
        }
        .map_err(LoadError::Thrown)?;
        let realm = cx.vm.current_realm.0;
        let key = module_key(realm, key, kind);
        loader(cx)?.modules.insert(key.clone(), m);
        added.push(key);
        Ok(m)
    };
    let root = compile(cx, key, source, kind, added).map_err(|e| match e {
        LoadError::Thrown(e) => LoadError::Parse(e),
        fault => fault,
    })?;
    let mut queue = vec![(root, key.to_string())];
    while let Some((m, key)) = queue.pop() {
        let requests = cx.vm.module(m).requests.clone();
        let kinds = cx.vm.module(m).request_types.clone();
        for (i, (spec, kind)) in requests.iter().zip(kinds).enumerate() {
            let realm = cx.vm.current_realm.0;
            if &**spec == "<module source>" {
                let dep = load_virtual_module_source(cx, realm, added)?;
                cx.vm.module_mut(m).resolved_deps[i] = Some(dep);
                continue;
            }
            let dep_key = resolve_specifier(&key, spec).ok_or_else(|| LoadError::Fault(format!("cannot resolve '{spec}' from {key}")))?;
            let dep = match loader(cx)?.modules.get(&module_key(realm, &dep_key, kind)).copied() {
                Some(d) => d,
                None => {
                    let d = compile(cx, &dep_key, None, kind, added)?;
                    queue.push((d, dep_key));
                    d
                }
            };
            cx.vm.module_mut(m).resolved_deps[i] = Some(dep);
        }
    }
    Ok(root)
}

/// The hooks of a Test262 realm: `import.meta` stays empty, `import()`
/// loads from the fixtures.
pub fn hooks() -> ModuleHooks {
    ModuleHooks { init_import_meta: |_, _, _| Ok(()), dynamic_import }
}

/// A function that calls `f` with `module` and `promise` before its own
/// arguments.
fn step(cx: &mut JsContext<'_>, f: NativeCallback, module: ModuleId, promise: ObjId) -> ObjId {
    let target = cx.vm.new_native_fn("", 1, f, false);
    let bound_args = vec![JsValue::from_i32(module.0 as i32), JsValue::from_obj(promise)];
    cx.vm.helper(ObjectKind::BoundFn { target, bound_this: JsValue::UNDEFINED, bound_args }, 1)
}

fn step_args(args: &[JsValue]) -> (ModuleId, ObjId) {
    let module = args[0].as_int().expect("module id") as u32;
    (ModuleId(module), args[1].as_obj().expect("import promise"))
}

/// `import(spec)`: the graph loads at once; linking and evaluation run in
/// a job after the calling script, and the promise resolves to the
/// namespace once the module has evaluated.
fn dynamic_import(cx: &mut JsContext<'_>, referrer: Option<ModuleId>, spec: &str) -> JsResult<ObjId> {
    typed_import(cx, referrer, spec, ModuleType::JavaScript)
}

/// `import(spec, { with: { type } })`: the same, for a module of `kind`.
pub fn typed_import(cx: &mut JsContext<'_>, referrer: Option<ModuleId>, spec: &str, kind: ModuleType) -> JsResult<ObjId> {
    start_dynamic_import(cx, referrer, spec, kind, false)
}

/// `import.defer(spec[, options])`: links and evaluates only transitive async
/// dependencies, resolving to the module's deferred namespace object.
pub fn deferred_import(cx: &mut JsContext<'_>, referrer: Option<ModuleId>, spec: &str, kind: ModuleType) -> JsResult<ObjId> {
    start_dynamic_import(cx, referrer, spec, kind, true)
}

fn load_virtual_module_source(cx: &mut JsContext<'_>, realm: u16, added: &mut Vec<String>) -> Result<ModuleId, LoadError> {
    let key = module_key(realm, "<module source>", ModuleType::JavaScript);
    if let Some(&m) = loader(cx)?.modules.get(&key) {
        return Ok(m);
    }
    let tag = cx.vm.heap.alloc_string(std::rc::Rc::from("ModuleSource"));
    let ms_proto = cx.vm.alloc_object(Some(cx.vm.realm.abstract_module_source_proto), ObjectKind::Ordinary);
    let src_obj = cx.vm.alloc_object(Some(ms_proto), ObjectKind::ModuleSource(tag));
    let m = module::source_export_module(cx.vm, "<module source>", src_obj).map_err(LoadError::Thrown)?;
    loader(cx)?.modules.insert(key.clone(), m);
    added.push(key);
    Ok(m)
}

/// `import.source(spec[, options])`: resolves to the concrete module source
/// object when available, or rejects with a `SyntaxError` for a SourceTextModule.
pub fn source_import(cx: &mut JsContext<'_>, referrer: Option<ModuleId>, spec: &str, kind: ModuleType) -> JsResult<ObjId> {
    if spec == "<module source>" {
        let mut added = Vec::new();
        let realm = cx.vm.current_realm.0;
        let m = match load_virtual_module_source(cx, realm, &mut added) {
            Ok(m) => m,
            Err(LoadError::Parse(e) | LoadError::Thrown(e)) => return Err(e),
            Err(LoadError::Fault(text)) => return Err(cx.vm.type_error(&text)),
        };
        let src_obj = cx.vm.module(m).module_source.unwrap();
        let promise = cx.vm.pending_promise(cx.vm.realm.promise_proto);
        cx.vm.settle(promise, Ok(JsValue::from_obj(src_obj)));
        return Ok(promise);
    }
    let from = match referrer {
        Some(m) => cx.vm.module(m).url.to_string(),
        None => harness::host(cx).map(|h| h.loader.case_id.clone()).unwrap_or_default(),
    };
    let loaded = match resolve_specifier(&from, spec) {
        Some(key) => load_typed(cx, &key, None, kind),
        None => Err(LoadError::Fault(format!("cannot resolve '{spec}' from {from}"))),
    };
    let m = match loaded {
        Ok(m) => m,
        Err(LoadError::Parse(e) | LoadError::Thrown(e)) => return Err(e),
        Err(LoadError::Fault(text)) => return Err(cx.vm.type_error(&text)),
    };
    let Some(src_obj) = cx.vm.module(m).module_source else {
        return Err(cx.vm.throw_error(crate::error::ErrorKind::SyntaxError, "Module does not have a source phase representation"));
    };
    let promise = cx.vm.pending_promise(cx.vm.realm.promise_proto);
    cx.vm.settle(promise, Ok(JsValue::from_obj(src_obj)));
    Ok(promise)
}

fn start_dynamic_import(
    cx: &mut JsContext<'_>,
    referrer: Option<ModuleId>,
    spec: &str,
    kind: ModuleType,
    deferred: bool,
) -> JsResult<ObjId> {
    let from = match referrer {
        Some(m) => cx.vm.module(m).url.to_string(),
        None => harness::host(cx).map(|h| h.loader.case_id.clone()).unwrap_or_default(),
    };
    let loaded = match resolve_specifier(&from, spec) {
        Some(key) => load_typed(cx, &key, None, kind),
        None => Err(LoadError::Fault(format!("cannot resolve '{spec}' from {from}"))),
    };
    let module = match loaded {
        Ok(m) => m,
        Err(LoadError::Parse(e) | LoadError::Thrown(e)) => return Err(e),
        Err(LoadError::Fault(text)) => return Err(cx.vm.type_error(&text)),
    };
    let proto = cx.vm.realm.promise_proto;
    let promise = cx.vm.pending_promise(proto);
    cx.root(JsValue::from_obj(promise));
    let ready = cx.vm.pending_promise(proto);
    cx.root(JsValue::from_obj(ready));
    cx.vm.settle(ready, Ok(JsValue::UNDEFINED));
    let link = step(cx, if deferred { link_and_evaluate_deferred } else { link_and_evaluate }, module, promise);
    cx.await_handlers(ready, link, None);
    Ok(promise)
}

fn link_and_evaluate(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (m, promise) = step_args(args);
    match module::link_module(cx, m).and_then(|_| module::evaluate_module(cx, m)) {
        Ok(evaluated) => {
            let yes = step(cx, import_fulfilled, m, promise);
            let no = step(cx, import_rejected, m, promise);
            cx.await_handlers(evaluated, yes, Some(no));
        }
        Err(JsException::Thrown(e)) => cx.vm.settle(promise, Err(e)),
        Err(e) => return Err(e),
    }
    Ok(JsValue::UNDEFINED)
}

fn link_and_evaluate_deferred(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (m, promise) = step_args(args);
    match module::link_module(cx, m).and_then(|_| crate::module_defer::evaluate_module_deferred(cx, m)) {
        Ok(Some(evaluated)) => {
            let yes = step(cx, import_fulfilled_deferred, m, promise);
            let no = step(cx, import_rejected, m, promise);
            cx.await_handlers(evaluated, yes, Some(no));
        }
        Ok(None) => {
            let ns = module::deferred_module_namespace(cx, m)?;
            cx.resolve_promise(promise, JsValue::from_obj(ns))?;
        }
        Err(JsException::Thrown(e)) => cx.vm.settle(promise, Err(e)),
        Err(e) => return Err(e),
    }
    Ok(JsValue::UNDEFINED)
}

fn import_fulfilled(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (m, promise) = step_args(args);
    let ns = module::module_namespace(cx, m)?;
    // A namespace that exports `then` is a thenable like any other.
    cx.resolve_promise(promise, JsValue::from_obj(ns))?;
    Ok(JsValue::UNDEFINED)
}

fn import_fulfilled_deferred(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (m, promise) = step_args(args);
    let ns = module::deferred_module_namespace(cx, m)?;
    cx.resolve_promise(promise, JsValue::from_obj(ns))?;
    Ok(JsValue::UNDEFINED)
}

fn import_rejected(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (_, promise) = step_args(args);
    cx.vm.settle(promise, Err(args.get(2).copied().unwrap_or(JsValue::UNDEFINED)));
    Ok(JsValue::UNDEFINED)
}
