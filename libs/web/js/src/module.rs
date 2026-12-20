//! ECMAScript source text module records, environments and evaluation.
use crate::builtins::object::PropDesc;
use crate::error::JsResult;
use crate::gc::Upvalue;
use crate::value::{FuncId, UpvalueId};
use crate::vm::Vm;
use crate::{Atom, ErrorKind, GcTracer, JsContext, JsException, JsValue, ObjId, ObjectKind};
use std::collections::HashSet;
use std::rc::Rc;

const TDZ_MESSAGE: &str = "Cannot access a lexical variable before initialization";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ModuleId(pub u32);

/// What a request's `type` attribute asks its module to be: source text,
/// parsed JSON, or a module whose only export, `default`, is the resource's
/// text or its bytes (`with { type: "json" | "text" | "bytes" }`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ModuleType {
    #[default]
    JavaScript,
    Json,
    Text,
    Bytes,
}

impl ModuleType {
    pub fn of_attribute(value: &str) -> Option<Self> {
        match value {
            "json" => Some(Self::Json),
            "text" => Some(Self::Text),
            "bytes" => Some(Self::Bytes),
            _ => None,
        }
    }
}

/// Whether an import evaluates its target module eagerly (`Evaluation`),
/// lazily on namespace access (`Defer`, TC39 `import-defer`), or requests its
/// static module source representation (`Source`, TC39 `source-phase-imports`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ImportPhase {
    #[default]
    Evaluation,
    Defer,
    Source,
}

/// `import(specifier, { with: { type } })` for a `type` other than source
/// text; a host without this hook supports no import attribute.
pub type TypedImportHook = fn(&mut JsContext<'_>, Option<ModuleId>, &str, ModuleType) -> JsResult<ObjId>;

/// `import.defer(specifier[, options])` hook.
pub type DeferredImportHook = fn(&mut JsContext<'_>, Option<ModuleId>, &str, ModuleType) -> JsResult<ObjId>;

/// `import.source(specifier[, options])` hook.
pub type SourceImportHook = fn(&mut JsContext<'_>, Option<ModuleId>, &str, ModuleType) -> JsResult<ObjId>;

/// Full ECMA-262 §13.3.10.1 `HostLoadImportedModule` hook for dynamic
/// `import()` / `import.defer()` / `import.source()` with arbitrary host
/// import attributes (e.g. `{ with: { type: "css" } }`), sorted by UTF-16
/// code-unit key order.
pub type AttributedImportHook =
    fn(&mut JsContext<'_>, Option<ModuleId>, &str, ImportPhase, &[(Rc<str>, Rc<str>)]) -> JsResult<ObjId>;

#[derive(Clone, Copy)]
pub struct ModuleHooks {
    pub init_import_meta: fn(&mut JsContext<'_>, ModuleId, ObjId) -> JsResult<()>,
    pub dynamic_import: fn(&mut JsContext<'_>, Option<ModuleId>, &str) -> JsResult<ObjId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleStatus { Unlinked, Linking, Linked, Evaluating, EvaluatingAsync, Evaluated }
use ModuleStatus::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportName { Named(Atom), Default, Namespace, DeferredNamespace, Source }

#[derive(Clone, Copy, Debug)]
pub struct ImportEntry {
    pub module_req: u32,
    pub import_name: ImportName,
    pub local_name: Atom,
    pub slot: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct IndirectExport {
    pub export_name: Atom,
    pub module_req: u32,
    pub import_name: ImportName,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleSlotKind { Import, Var, Lexical, HoistedFn }

pub struct ModuleRecord {
    pub id: ModuleId,
    pub url: Rc<str>,
    pub status: ModuleStatus,
    pub requests: Vec<Rc<str>>,
    /// The `type` attribute of each request.
    pub request_types: Vec<ModuleType>,
    /// The sorted `(key, value)` import attributes of each request.
    pub request_attributes: Vec<Vec<(Rc<str>, Rc<str>)>>,
    /// The evaluation phase of each request.
    pub request_phases: Vec<ImportPhase>,
    /// The `default` export of a module made by `default_export_module`.
    pub default_value: Option<JsValue>,
    /// Concrete `%AbstractModuleSource%` instance for a host module with a
    /// source-phase representation (`None` for SourceTextModule).
    pub module_source: Option<ObjId>,
    /// Synthetic module (JSON/text/bytes), not a Cyclic Module Record.
    pub is_synthetic: bool,
    pub resolved_deps: Vec<Option<ModuleId>>,
    pub slot_kinds: Vec<ModuleSlotKind>,
    pub import_entries: Vec<ImportEntry>,
    pub local_exports: Vec<(Atom, u16)>,
    pub indirect_exports: Vec<IndirectExport>,
    pub star_exports: Vec<u32>,
    pub hoisted_fns: Vec<(u16, FuncId)>,
    pub body_func: FuncId,
    pub has_tla: bool,
    pub async_eval: bool,
    pub async_eval_order: u64,
    pub upvalues: Vec<UpvalueId>,
    pub namespace: Option<ObjId>,
    pub deferred_namespace: Option<ObjId>,
    pub import_meta: Option<ObjId>,
    pub dfs_index: u32,
    pub dfs_ancestor_index: u32,
    pub cycle_root: Option<ModuleId>,
    pub pending_async_deps: usize,
    pub async_parents: Vec<ModuleId>,
    pub top_level_cap: Option<(ObjId, ObjId, ObjId)>,
    pub eval_error: Option<JsValue>,
}

impl ModuleRecord {
    pub(crate) fn trace(&self, t: &mut GcTracer<'_>) {
        t.mark_func(self.body_func);
        for &(_, func) in &self.hoisted_fns { t.mark_func(func); }
        for &cell in &self.upvalues { t.mark_upvalue(cell); }
        for o in [self.namespace, self.deferred_namespace, self.import_meta, self.module_source].into_iter().flatten() { t.mark_obj(o); }
        if let Some((p, yes, no)) = self.top_level_cap {
            for o in [p, yes, no] { t.mark_obj(o); }
        }
        for v in [self.eval_error, self.default_value].into_iter().flatten() { t.mark_value(v); }
        for &(name, _) in &self.local_exports { t.mark_atom(name); }
        for e in &self.import_entries {
            t.mark_atom(e.local_name);
            if let ImportName::Named(n) = e.import_name { t.mark_atom(n); }
        }
        for e in &self.indirect_exports {
            t.mark_atom(e.export_name);
            if let ImportName::Named(n) = e.import_name { t.mark_atom(n); }
        }
    }

    fn dep(&self, req: u32) -> ModuleId {
        self.resolved_deps[req as usize].expect("linked dependency")
    }
}

impl Vm {
    pub(crate) fn module(&self, m: ModuleId) -> &ModuleRecord { &self.modules[m.0 as usize] }
    pub(crate) fn module_mut(&mut self, m: ModuleId) -> &mut ModuleRecord { &mut self.modules[m.0 as usize] }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResolvedExport { Binding(ModuleId, u16), Namespace(ModuleId), DeferredNamespace(ModuleId), Source(ModuleId), Ambiguous }

/// ResolveExport keeps a shared resolve set. Multiple star paths are ambiguous
/// only when they end at different bindings.
fn resolve_export(vm: &Vm, module: ModuleId, name: ImportName) -> Option<ResolvedExport> {
    let mut seen = HashSet::new();
    let mut todo = vec![(module, name)];
    let mut result = None;
    while let Some((m, import)) = todo.pop() {
        let binding = match import {
            ImportName::Namespace => ResolvedExport::Namespace(m),
            ImportName::DeferredNamespace => ResolvedExport::DeferredNamespace(m),
            ImportName::Source => ResolvedExport::Source(m),
            _ => {
                let name = match import { ImportName::Named(n) => n, _ => Atom::DEFAULT };
                if !seen.insert((m, name)) { continue; }
                let rec = vm.module(m);
                if let Some(&(_, slot)) = rec.local_exports.iter().find(|&&(n, _)| n == name) {
                    ResolvedExport::Binding(m, slot)
                } else if let Some(e) = rec.indirect_exports.iter().find(|e| e.export_name == name) {
                    todo.push((rec.dep(e.module_req), e.import_name));
                    continue;
                } else {
                    if name != Atom::DEFAULT {
                        todo.extend(rec.star_exports.iter().map(|&req| (rec.dep(req), import)));
                    }
                    continue;
                }
            }
        };
        if result.is_some_and(|prev| prev != binding) { return Some(ResolvedExport::Ambiguous); }
        result = Some(binding);
    }
    result
}

fn checked_export(vm: &mut Vm, m: ModuleId, import: ImportName) -> JsResult<ResolvedExport> {
    let error = match resolve_export(vm, m, import) {
        Some(ResolvedExport::Ambiguous) => "Ambiguous star export",
        None => "Module does not provide an export named",
        Some(resolved) => return Ok(resolved),
    };
    let name = match import { ImportName::Named(n) => n, _ => Atom::DEFAULT };
    Err(vm.throw_error(ErrorKind::SyntaxError, &format!("{error} '{}'", vm.atoms.to_rc(name))))
}

fn exported_names(vm: &Vm, m: ModuleId) -> HashSet<Atom> {
    let mut seen = HashSet::new();
    let mut names = HashSet::new();
    let mut todo = vec![m];
    while let Some(dep) = todo.pop() {
        if !seen.insert(dep) { continue; }
        let rec = vm.module(dep);
        names.extend(rec.local_exports.iter().map(|e| e.0).chain(rec.indirect_exports.iter().map(|e| e.export_name))
            .filter(|&n| dep == m || n != Atom::DEFAULT));
        todo.extend(rec.star_exports.iter().map(|&r| rec.dep(r)));
    }
    names
}

fn namespace_shell(vm: &mut Vm, m: ModuleId, deferred: bool, todo: &mut Vec<(ModuleId, bool)>) -> ObjId {
    let existing = if deferred { vm.module(m).deferred_namespace } else { vm.module(m).namespace };
    if let Some(ns) = existing { return ns; }
    if deferred { vm.has_deferred_ns = true; }
    let ns = vm.alloc_object(
        None,
        ObjectKind::ModuleNamespace(Box::new(crate::object::ModuleNamespaceData {
            module: m,
            exports: Vec::new(),
            deferred,
        })),
    );
    vm.heap.obj_mut(ns).set_extensible(false);
    if deferred { vm.module_mut(m).deferred_namespace = Some(ns); } else { vm.module_mut(m).namespace = Some(ns); }
    todo.push((m, deferred));
    ns
}

pub(crate) fn module_namespace(cx: &mut JsContext, m: ModuleId) -> JsResult<ObjId> {
    module_namespace_phase(cx, m, false)
}

pub(crate) fn deferred_module_namespace(cx: &mut JsContext, m: ModuleId) -> JsResult<ObjId> {
    module_namespace_phase(cx, m, true)
}

fn module_namespace_phase(cx: &mut JsContext, m: ModuleId, deferred: bool) -> JsResult<ObjId> {
    let vm = &mut *cx.vm;
    if vm.module(m).status == Unlinked { return Err(vm.type_error("Module has not been linked")); }
    let mut todo = Vec::new();
    let ns = namespace_shell(vm, m, deferred, &mut todo);
    while let Some((owner, owner_deferred)) = todo.pop() {
        let mut exports = Vec::new();
        for name in exported_names(vm, owner) {
            let cell = match resolve_export(vm, owner, ImportName::Named(name)) {
                Some(ResolvedExport::Binding(dep, slot)) => vm.module(dep).upvalues[slot as usize],
                Some(ResolvedExport::Namespace(dep)) => {
                    let target = namespace_shell(vm, dep, false, &mut todo);
                    vm.heap.alloc_upvalue(Upvalue::Closed(JsValue::from_obj(target)))
                }
                Some(ResolvedExport::DeferredNamespace(dep)) => {
                    let target = namespace_shell(vm, dep, true, &mut todo);
                    vm.heap.alloc_upvalue(Upvalue::Closed(JsValue::from_obj(target)))
                }
                Some(ResolvedExport::Source(dep)) => {
                    let val = vm.module(dep).module_source.map_or(JsValue::HOLE, JsValue::from_obj);
                    vm.heap.alloc_upvalue(Upvalue::Closed(val))
                }
                Some(ResolvedExport::Ambiguous) | None => continue,
            };
            exports.push((name, cell));
        }
        exports.sort_by(|a, b| vm.atoms.to_rc(a.0).encode_utf16().cmp(vm.atoms.to_rc(b.0).encode_utf16()));
        vm.heap.note_alloc(exports.capacity() * std::mem::size_of::<(Atom, UpvalueId)>());
        let target = if owner_deferred { vm.module(owner).deferred_namespace.unwrap() } else { vm.module(owner).namespace.unwrap() };
        vm.set_object_kind(
            target,
            ObjectKind::ModuleNamespace(Box::new(crate::object::ModuleNamespaceData {
                module: owner,
                exports,
                deferred: owner_deferred,
            })),
        );
    }
    Ok(ns)
}

fn ns_deferred(vm: &Vm, obj: ObjId) -> bool {
    matches!(&vm.heap.obj(obj).kind, ObjectKind::ModuleNamespace(ns) if ns.deferred)
}

fn ns_tag(vm: &mut Vm, deferred: bool) -> JsValue {
    if deferred { vm.new_string("Deferred Module") } else { vm.atom_to_value(Atom::MODULE) }
}

pub(crate) fn ns_get(cx: &mut JsContext, obj: ObjId, key: Atom) -> JsResult<JsValue> {
    let deferred = ns_deferred(cx.vm, obj);
    if crate::module_defer::is_symbol_like(cx.vm, key, deferred) {
        return Ok(if key == Atom::SYM_TO_STRING_TAG { ns_tag(cx.vm, deferred) } else { JsValue::UNDEFINED });
    }
    crate::module_defer::ensure_ns_exports(cx, obj)?;
    let ObjectKind::ModuleNamespace(ns) = &cx.vm.heap.obj(obj).kind else { unreachable!() };
    let Some(&(_, cell)) = ns.exports.iter().find(|&&(k, _)| k == key) else { return Ok(JsValue::UNDEFINED) };
    let value = match cx.vm.heap.upvalue(cell) { Upvalue::Closed(v) => v, Upvalue::Open(i) => cx.vm.stack[i] };
    if value.is_hole() { Err(cx.vm.reference_error(TDZ_MESSAGE)) } else { Ok(value) }
}

pub(crate) fn ns_has(cx: &mut JsContext, obj: ObjId, key: Atom) -> JsResult<bool> {
    let deferred = ns_deferred(cx.vm, obj);
    if crate::module_defer::is_symbol_like(cx.vm, key, deferred) {
        return Ok(key == Atom::SYM_TO_STRING_TAG);
    }
    crate::module_defer::ensure_ns_exports(cx, obj)?;
    let ObjectKind::ModuleNamespace(ns) = &cx.vm.heap.obj(obj).kind else { unreachable!() };
    Ok(ns.exports.iter().any(|&(k, _)| k == key))
}

pub(crate) fn ns_get_own_prop(cx: &mut JsContext, obj: ObjId, key: Atom) -> JsResult<Option<PropDesc>> {
    let deferred = ns_deferred(cx.vm, obj);
    if crate::module_defer::is_symbol_like(cx.vm, key, deferred) {
        if key == Atom::SYM_TO_STRING_TAG {
            return Ok(Some(PropDesc { value: Some(ns_tag(cx.vm, deferred)), writable: Some(false),
                enumerable: Some(false), configurable: Some(false), ..Default::default() }));
        }
        return Ok(None);
    }
    crate::module_defer::ensure_ns_exports(cx, obj)?;
    let Some(flags) = cx.vm.own_flags(obj, key) else { return Ok(None) };
    Ok(Some(PropDesc { value: Some(ns_get(cx, obj, key)?), writable: Some(flags.writable()),
        enumerable: Some(flags.enumerable()), configurable: Some(false), ..Default::default() }))
}

pub(crate) fn ns_define_own_prop(cx: &mut JsContext, obj: ObjId, key: Atom, desc: PropDesc) -> JsResult<bool> {
    let deferred = ns_deferred(cx.vm, obj);
    if crate::module_defer::is_symbol_like(cx.vm, key, deferred) {
        let current = ns_get_own_prop(cx, obj, key)?;
        return Ok(PropDesc::is_compatible(cx.vm, false, desc, current));
    }
    let current = ns_get_own_prop(cx, obj, key)?;
    let Some(current) = current else { return Ok(false) };
    Ok(!desc.is_accessor() && desc.configurable != Some(true) && desc.enumerable != Some(false)
        && desc.writable != Some(false) && desc.value.is_none_or(|v| cx.vm.same_value(v, current.value.unwrap())))
}

pub(crate) fn ns_delete_raw(vm: &Vm, obj: ObjId, key: Atom) -> bool { vm.own_flags(obj, key).is_none() }

pub(crate) fn ns_delete(cx: &mut JsContext, obj: ObjId, key: Atom) -> JsResult<bool> {
    let deferred = ns_deferred(cx.vm, obj);
    if crate::module_defer::is_symbol_like(cx.vm, key, deferred) {
        return Ok(key != Atom::SYM_TO_STRING_TAG);
    }
    crate::module_defer::ensure_ns_exports(cx, obj)?;
    Ok(cx.vm.own_flags(obj, key).is_none())
}

pub(crate) fn ns_own_keys_raw(vm: &Vm, obj: ObjId) -> Vec<Atom> {
    let ObjectKind::ModuleNamespace(ns) = &vm.heap.obj(obj).kind else { unreachable!() };
    ns.exports.iter().map(|e| e.0).chain(std::iter::once(Atom::SYM_TO_STRING_TAG)).collect()
}

pub(crate) fn ns_own_keys(cx: &mut JsContext, obj: ObjId) -> JsResult<Vec<Atom>> {
    crate::module_defer::ensure_ns_exports(cx, obj)?;
    Ok(ns_own_keys_raw(cx.vm, obj))
}

fn link_component(cx: &mut JsContext, members: &[ModuleId]) -> JsResult<()> {
    for &m in members {
        let vm = &mut *cx.vm;
        let rec = &mut vm.modules[m.0 as usize];
        for &kind in &rec.slot_kinds {
            let initial = if kind == ModuleSlotKind::Var { JsValue::UNDEFINED } else { JsValue::HOLE };
            rec.upvalues.push(vm.heap.alloc_upvalue(Upvalue::Closed(initial)));
        }
        if let Some(value) = rec.default_value {
            let cell = rec.upvalues[rec.local_exports[0].1 as usize];
            vm.heap.set_upvalue(cell, Upvalue::Closed(value));
        }
    }
    for &m in members {
        for i in 0..cx.vm.module(m).import_entries.len() {
            let rec = cx.vm.module(m);
            let e = rec.import_entries[i];
            let dep = rec.dep(e.module_req);
            let cell = match checked_export(cx.vm, dep, e.import_name)? {
                ResolvedExport::Binding(origin, slot) => cx.vm.module(origin).upvalues[slot as usize],
                ResolvedExport::Namespace(origin) => {
                    let ns = module_namespace(cx, origin)?;
                    cx.vm.heap.alloc_upvalue(Upvalue::Closed(JsValue::from_obj(ns)))
                }
                ResolvedExport::DeferredNamespace(origin) => {
                    let ns = deferred_module_namespace(cx, origin)?;
                    cx.vm.heap.alloc_upvalue(Upvalue::Closed(JsValue::from_obj(ns)))
                }
                ResolvedExport::Source(origin) => {
                    let Some(src) = cx.vm.module(origin).module_source else {
                        return Err(cx.vm.throw_error(ErrorKind::SyntaxError, "Module does not have a source phase representation"));
                    };
                    cx.vm.heap.alloc_upvalue(Upvalue::Closed(JsValue::from_obj(src)))
                }
                ResolvedExport::Ambiguous => unreachable!(),
            };
            cx.vm.module_mut(m).upvalues[e.slot as usize] = cell;
        }
        for i in 0..cx.vm.module(m).indirect_exports.len() {
            let name = cx.vm.module(m).indirect_exports[i].export_name;
            checked_export(cx.vm, m, ImportName::Named(name))?;
        }
    }
    for &m in members {
        for i in 0..cx.vm.module(m).hoisted_fns.len() {
            let rec = cx.vm.module(m);
            let (slot, func) = rec.hoisted_fns[i];
            let cell = rec.upvalues[slot as usize];
            let captures = cx.vm.heap.func(func).upvalue_descs.iter().map(|d| {
                debug_assert!(!d.is_local);
                rec.upvalues[d.index as usize]
            }).collect();
            let closure = cx.closure_object(func, captures, None);
            cx.vm.heap.set_upvalue(cell, Upvalue::Closed(closure));
        }
        cx.vm.module_mut(m).status = Linked;
    }
    Ok(())
}

/// Iterative Tarjan traversal. The DFS frames track the next outgoing edge;
/// the SCC stack retains finished descendants until their root completes.
#[derive(Default)]
struct Traversal {
    frames: Vec<(ModuleId, Vec<ModuleId>, usize)>,
    stack: Vec<ModuleId>,
    index: u32,
}

impl Traversal {
    fn visit(&mut self, vm: &mut Vm, m: ModuleId, status: ModuleStatus, deps: Vec<ModuleId>) {
        let rec = vm.module_mut(m);
        rec.status = status;
        rec.dfs_index = self.index;
        rec.dfs_ancestor_index = self.index;
        self.index += 1;
        self.frames.push((m, deps, 0));
        self.stack.push(m);
    }

    fn visit_eval(&mut self, vm: &mut Vm, m: ModuleId) {
        let mut eval_list = Vec::new();
        let req_count = vm.module(m).resolved_deps.len();
        for i in 0..req_count {
            let dep = vm.module(m).resolved_deps[i].expect("linked dependency");
            let phase = vm.module(m).request_phases.get(i).copied().unwrap_or(ImportPhase::Evaluation);
            if phase == ImportPhase::Source {
                continue;
            }
            if phase == ImportPhase::Defer {
                for extra in crate::module_defer::gather_async_transitive_deps(vm, dep) {
                    if !eval_list.contains(&extra) {
                        eval_list.push(extra);
                    }
                }
            } else if !eval_list.contains(&dep) {
                eval_list.push(dep);
            }
        }
        self.visit(vm, m, Evaluating, eval_list);
    }

    fn back_edge(&self, vm: &mut Vm, m: ModuleId, dep: ModuleId) {
        vm.module_mut(m).dfs_ancestor_index = vm.module(m).dfs_ancestor_index.min(vm.module(dep).dfs_ancestor_index);
    }

    fn component_start(&self, vm: &Vm, m: ModuleId) -> Option<usize> {
        (vm.module(m).dfs_index == vm.module(m).dfs_ancestor_index)
            .then(|| self.stack.iter().rposition(|&id| id == m).unwrap())
    }
}

pub(crate) fn link_module(cx: &mut JsContext, root: ModuleId) -> JsResult<()> {
    if cx.vm.module(root).status != Unlinked { return Ok(()); }
    let mut dfs = Traversal::default();
    dfs.visit(cx.vm, root, Linking, Vec::new());
    let result = (|| {
        while let Some(&(m, _, edge)) = dfs.frames.last() {
            if let Some(dep) = cx.vm.module(m).resolved_deps.get(edge).copied() {
                let dep = dep.ok_or_else(|| cx.vm.throw_error(ErrorKind::SyntaxError, "Unresolved module dependency"))?;
                match cx.vm.module(dep).status {
                    Unlinked => { dfs.visit(cx.vm, dep, Linking, Vec::new()); continue; }
                    Linking => dfs.back_edge(cx.vm, m, dep),
                    _ => {}
                }
                dfs.frames.last_mut().unwrap().2 += 1;
            } else {
                if let Some(start) = dfs.component_start(cx.vm, m) {
                    link_component(cx, &dfs.stack[start..])?;
                    dfs.stack.truncate(start);
                }
                dfs.frames.pop();
            }
        }
        Ok(())
    })();
    if result.is_err() {
        for m in dfs.stack {
            let rec = cx.vm.module_mut(m);
            rec.status = Unlinked;
            rec.upvalues.clear();
            rec.namespace = None;
            rec.deferred_namespace = None;
        }
    }
    result
}

/// Runs from bytecode, not through a native frame, so the roots the host
/// hook pushes are dropped here on both paths.
pub(crate) fn exec_import_meta(cx: &mut JsContext, m: ModuleId) -> JsResult<JsValue> {
    if let Some(meta) = cx.vm.module(m).import_meta { return Ok(JsValue::from_obj(meta)); }
    let meta = cx.vm.alloc_object(None, ObjectKind::Ordinary);
    cx.vm.module_mut(m).import_meta = Some(meta);
    if let Some(hooks) = cx.vm.module_hooks {
        if let Err(e) = cx.with_temp_roots(|cx| (hooks.init_import_meta)(cx, m, meta)) {
            cx.vm.module_mut(m).import_meta = None;
            return Err(e);
        }
    }
    Ok(JsValue::from_obj(meta))
}

/// Like `exec_import_meta`, drops the roots the loader hook pushed.
pub(crate) fn exec_dynamic_import(
    cx: &mut JsContext,
    referrer: Option<ModuleId>,
    spec: JsValue,
    options: Option<JsValue>,
    phase: ImportPhase,
) -> JsResult<JsValue> {
    let result = cx.with_temp_roots(|cx| {
        if let Some(o) = options { cx.root(o); }
        let s = cx.to_string(spec)?;
        if let Some(attr_hook) = cx.vm.attributed_import_hook {
            let mut attrs = match options {
                Some(o) => collect_import_attributes(cx, o)?,
                None => Vec::new(),
            };
            attrs.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            return attr_hook(cx, referrer, &s, phase, &attrs);
        }
        let kind = match options {
            Some(o) => check_import_options(cx, o)?,
            None => ModuleType::JavaScript,
        };
        if phase == ImportPhase::Source {
            if let Some(source_hook) = cx.vm.source_import_hook {
                return source_hook(cx, referrer, &s, kind);
            }
            return Err(cx.vm.throw_error(ErrorKind::SyntaxError, "Module does not have a source phase representation"));
        }
        if phase == ImportPhase::Defer {
            if let Some(defer_hook) = cx.vm.deferred_import_hook {
                return defer_hook(cx, referrer, &s, kind);
            }
        }
        let hooks = cx.vm.module_hooks.ok_or_else(|| cx.vm.type_error("Dynamic import has no module loader"))?;
        match cx.vm.typed_import_hook.filter(|_| kind != ModuleType::JavaScript) {
            Some(typed) => typed(cx, referrer, &s, kind),
            None => (hooks.dynamic_import)(cx, referrer, &s),
        }
    });
    let promise = match result {
        Ok(p) => p,
        Err(JsException::Thrown(e)) => {
            let p = cx.vm.pending_promise(cx.vm.realm.promise_proto);
            cx.vm.settle(p, Err(e));
            p
        }
        Err(e) => return Err(e),
    };
    Ok(JsValue::from_obj(promise))
}

/// Validates the second argument of `import()` (ECMA-262 §13.3.10.1
/// `EvaluateImportCall`) and returns its own enumerable string-valued
/// `with` attributes in property enumeration order.
fn collect_import_attributes(cx: &mut JsContext, options: JsValue) -> JsResult<Vec<(Rc<str>, Rc<str>)>> {
    if options.is_undefined() { return Ok(Vec::new()); }
    if !options.is_object() { return Err(cx.vm.type_error("The second argument of import() must be an object")); }
    let with = cx.get_named(options, "with")?;
    if with.is_undefined() { return Ok(Vec::new()); }
    let Some(attributes) = with.as_obj() else {
        return Err(cx.vm.type_error("The 'with' option of import() must be an object"));
    };
    cx.root(with);
    let keys = crate::builtins::object::enumerable_keys_cx(cx, attributes)?;
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let value = cx.get_prop(attributes, key, with)?;
        if !value.is_string() {
            return Err(cx.vm.type_error("Import attribute values must be strings"));
        }
        let name = cx.vm.atoms.to_rc(key);
        let text = cx.to_string(value)?;
        out.push((name, text));
    }
    Ok(out)
}

/// The second argument of `import()` (ECMA-262 EvaluateImportCall): an
/// object whose `with` holds string-valued attributes. The one attribute
/// is `type`, with a value `ModuleType` names, for a host that set a
/// typed import hook; any other is a TypeError (ECMA-262 §13.3.10.1 step 13.f).
fn check_import_options(cx: &mut JsContext, options: JsValue) -> JsResult<ModuleType> {
    let mut kind = ModuleType::JavaScript;
    let mut unsupported: Option<Rc<str>> = None;
    for (name, value) in collect_import_attributes(cx, options)? {
        let found = (&*name == "type")
            .then(|| ModuleType::of_attribute(&value))
            .flatten()
            .filter(|_| cx.vm.typed_import_hook.is_some());
        match found {
            Some(f) => kind = f,
            None => drop(unsupported.get_or_insert(name)),
        }
    }
    match unsupported {
        Some(name) => Err(cx.vm.type_error(&format!("Import attribute '{name}' is not supported"))),
        None => Ok(kind),
    }
}

/// A module whose only export, `default`, is `value`: the synthetic module
/// of a JSON, text or bytes import. It is a source text module with one `var`,
/// which linking fills in.
pub(crate) fn default_export_module(vm: &mut Vm, url: &str, value: JsValue) -> Result<ModuleId, JsException> {
    let m = crate::compile_module_in(vm, "export { value as default }; var value;", url)?;
    let rec = vm.module_mut(m);
    rec.default_value = Some(value);
    rec.is_synthetic = true;
    Ok(m)
}

/// A synthetic module carrying a concrete `%AbstractModuleSource%` instance.
pub(crate) fn source_export_module(vm: &mut Vm, url: &str, source_obj: ObjId) -> Result<ModuleId, JsException> {
    let m = crate::compile_module_in(vm, "", url)?;
    let rec = vm.module_mut(m);
    rec.module_source = Some(source_obj);
    rec.is_synthetic = true;
    Ok(m)
}

/// ECMA-262 §16.2.1.12 `ParseJSONModule`: parses `json` as a single JSON value
/// and returns a synthetic module whose only export, `default`, is that value.
pub(crate) fn json_module(cx: &mut JsContext<'_>, url: &str, json: &str) -> Result<ModuleId, JsException> {
    cx.with_temp_roots(|cx| {
        let value = crate::builtins::json::parse_whole(cx, json)?;
        cx.root(value);
        default_export_module(cx.vm, url, value)
    })
}

fn execute_module(cx: &mut JsContext, m: ModuleId) -> JsResult<JsValue> {
    let rec = cx.vm.module(m);
    let closure = cx.closure_object(rec.body_func, rec.upvalues.clone(), None);
    cx.call(closure, JsValue::UNDEFINED, &[])
}

fn execute_sync_module(cx: &mut JsContext, m: ModuleId) -> JsResult<()> {
    execute_module(cx, m).map(|_| ())
}

fn execute_async_module(cx: &mut JsContext, m: ModuleId) -> JsResult<()> {
    let promise = execute_module(cx, m)?.as_obj().expect("async module body promise");
    let target = match cx.vm.module_eval_cb {
        Some(cb) => cb,
        None => {
            let cb = cx.vm.new_native_fn("", 4, on_async_module_settled, false);
            cx.vm.module_eval_cb = Some(cb);
            cb
        }
    };
    // The order tags this run: a reaction left by a run that a budget
    // overrun aborted must not settle a later run of the same module.
    let order = JsValue::number(cx.vm.module(m).async_eval_order as f64);
    let mut handler = |reject| {
        cx.vm.heap.note_alloc(3 * std::mem::size_of::<JsValue>());
        cx.vm.helper(ObjectKind::new_bound_fn(
            target, JsValue::UNDEFINED,
            vec![JsValue::from_i32(m.0 as i32), JsValue::from_bool(reject), order],
        ), 1)
    };
    let yes = handler(false);
    let no = handler(true);
    cx.await_handlers(promise, yes, Some(no));
    Ok(())
}

fn mark_evaluated(vm: &mut Vm, m: ModuleId, result: Result<JsValue, JsValue>) {
    let rec = vm.module_mut(m);
    rec.status = Evaluated;
    rec.async_eval = false;
    rec.eval_error = result.err();
    if let Some((p, _, _)) = rec.top_level_cap { vm.settle(p, result); }
}

fn async_module_rejected(vm: &mut Vm, m: ModuleId, reason: JsValue) {
    let mut todo = vec![m];
    while let Some(dep) = todo.pop() {
        if !vm.module(dep).async_eval { continue; }
        mark_evaluated(vm, dep, Err(reason));
        todo.append(&mut vm.module_mut(dep).async_parents);
    }
}

/// GatherAvailableAncestors follows ready synchronous parents transitively.
/// A parent with its own await will wake its ancestors on a later reaction.
fn gather_available_ancestors(vm: &mut Vm, m: ModuleId) -> Vec<ModuleId> {
    let mut todo = vec![m];
    let mut ready = Vec::new();
    while let Some(dep) = todo.pop() {
        // Keep the edges until execution. If a ready synchronous parent
        // throws, rejection still has to reach every parent gathered here.
        for i in 0..vm.module(dep).async_parents.len() {
            let parent = vm.module(dep).async_parents[i];
            let rec = vm.module(parent);
            if !rec.async_eval || vm.module(rec.cycle_root.unwrap_or(parent)).eval_error.is_some() { continue; }
            let rec = vm.module_mut(parent);
            rec.pending_async_deps -= 1;
            if rec.pending_async_deps == 0 {
                ready.push(parent);
                if !rec.has_tla { todo.push(parent); }
            }
        }
    }
    ready.sort_unstable_by_key(|&m| vm.module(m).async_eval_order);
    ready
}

/// The module's cycle root has already failed (ECMA-262 16.2.1.5.3.4 step 10.a).
fn cycle_failed(vm: &Vm, m: ModuleId) -> bool {
    vm.module(vm.module(m).cycle_root.unwrap_or(m)).eval_error.is_some()
}

fn on_async_module_settled(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let m = ModuleId(args[0].as_int().unwrap() as u32);
    let rec = cx.vm.module(m);
    let order = args[2].as_number().map(|n| n as u64);
    if !rec.async_eval || order != Some(rec.async_eval_order) || cycle_failed(cx.vm, m) { return Ok(JsValue::UNDEFINED); }
    if args[1].as_bool() == Some(true) {
        async_module_rejected(cx.vm, m, args[3]);
    } else {
        mark_evaluated(cx.vm, m, Ok(JsValue::UNDEFINED));
        let ready = gather_available_ancestors(cx.vm, m);
        cx.vm.module_mut(m).async_parents.clear();
        for parent in ready {
            if !cx.vm.module(parent).async_eval || cycle_failed(cx.vm, parent) { continue; }
            if cx.vm.module(parent).has_tla {
                execute_async_module(cx, parent)?;
            } else {
                match execute_sync_module(cx, parent) {
                    Ok(()) => {
                        mark_evaluated(cx.vm, parent, Ok(JsValue::UNDEFINED));
                        cx.vm.module_mut(parent).async_parents.clear();
                    }
                    Err(JsException::Thrown(e)) => async_module_rejected(cx.vm, parent, e),
                    Err(e) => return Err(e),
                }
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn inner_module_evaluation(cx: &mut JsContext, root: ModuleId, dfs: &mut Traversal) -> JsResult<()> {
    dfs.visit_eval(cx.vm, root);
    while let Some((m, dep_opt)) = dfs.frames.last().map(|(m, list, edge)| (*m, list.get(*edge).copied())) {
        if let Some(dep) = dep_opt {
            let req = match cx.vm.module(dep).status {
                Linked => { dfs.visit_eval(cx.vm, dep); continue; }
                Evaluating => { dfs.back_edge(cx.vm, m, dep); dep }
                EvaluatingAsync | Evaluated => {
                    let root = cx.vm.module(dep).cycle_root.unwrap_or(dep);
                    if let Some(e) = cx.vm.module(root).eval_error { return Err(JsException::Thrown(e)); }
                    root
                }
                _ => return Err(cx.vm.type_error("Module has not been linked")),
            };
            let target = cx.vm.module_mut(req);
            if target.async_eval && !target.async_parents.contains(&m) {
                target.async_parents.push(m);
                cx.vm.module_mut(m).pending_async_deps += 1;
            }
            dfs.frames.last_mut().unwrap().2 += 1;
            continue;
        }
        let rec = cx.vm.module(m);
        if rec.pending_async_deps > 0 || rec.has_tla {
            cx.vm.async_eval_seq += 1;
            let order = cx.vm.async_eval_seq;
            let rec = cx.vm.module_mut(m);
            rec.async_eval = true;
            rec.async_eval_order = order;
            if rec.pending_async_deps == 0 { execute_async_module(cx, m)?; }
        } else {
            execute_sync_module(cx, m)?;
        }
        if let Some(start) = dfs.component_start(cx.vm, m) {
            for member in dfs.stack.drain(start..).rev() {
                let rec = cx.vm.module_mut(member);
                rec.cycle_root = Some(m);
                rec.status = if rec.async_eval { EvaluatingAsync } else { Evaluated };
            }
        }
        dfs.frames.pop();
    }
    Ok(())
}

/// Evaluate a linked graph. Cache a script failure on its unfinished cycle,
/// but restore retryable state and detach async parents on a budget abort.
pub(crate) fn evaluate_linked(cx: &mut JsContext, root: ModuleId) -> JsResult<()> {
    let mut dfs = Traversal::default();
    let Err(error) = inner_module_evaluation(cx, root, &mut dfs) else { return Ok(()) };
    for &m in &dfs.stack {
        let rec = cx.vm.module_mut(m);
        rec.async_eval = false;
        match error {
            JsException::Thrown(value) => {
                rec.cycle_root = Some(root);
                rec.eval_error = Some(value);
                rec.status = Evaluated;
            }
            JsException::BudgetExceeded => {
                rec.status = Linked;
                rec.pending_async_deps = 0;
                rec.async_parents.clear();
                rec.top_level_cap = None;
            }
        }
    }
    if error == JsException::BudgetExceeded {
        let aborted: HashSet<_> = dfs.stack.into_iter().collect();
        for rec in &mut cx.vm.modules {
            rec.async_parents.retain(|p| !aborted.contains(p));
        }
    }
    Err(error)
}

pub(crate) fn evaluate_module(cx: &mut JsContext, root: ModuleId) -> JsResult<ObjId> {
    let root = match cx.vm.module(root).status {
        Evaluated | EvaluatingAsync => cx.vm.module(root).cycle_root.unwrap_or(root),
        Linked => root,
        _ => return Err(cx.vm.type_error("Module is not ready to evaluate")),
    };
    if let Some((p, _, _)) = cx.vm.module(root).top_level_cap { return Ok(p); }
    let promise = cx.vm.pending_promise(cx.vm.realm.promise_proto);
    let (yes, no) = cx.vm.resolving_functions(promise);
    cx.vm.module_mut(root).top_level_cap = Some((promise, yes, no));
    if cx.vm.module(root).status == EvaluatingAsync { return Ok(promise); }
    if cx.vm.module(root).status == Linked {
        // Script errors settle the top-level promise below.
        match evaluate_linked(cx, root) {
            Ok(()) | Err(JsException::Thrown(_)) => {}
            Err(error) => return Err(error),
        }
    }
    if cx.vm.module(root).status == Evaluated {
        let result = cx.vm.module(root).eval_error.map_or(Ok(JsValue::UNDEFINED), Err);
        cx.vm.settle(promise, result);
    }
    Ok(promise)
}
