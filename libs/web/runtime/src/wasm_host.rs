//! Store addresses are owned by GC wrappers. A suspended interpreter roots its frames and
//! reference operands across JavaScript calls. The store is borrowed only while executing Wasm.
use crate::js_host::{arg, with_host, WebHost};
use crate::wasm_js::{from_iterable, from_js, to_js};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsException, JsValue, ObjId, PropFlags, RealmId};
use makepad_web_wasm::{CompiledModule, ExternVal, FuncAddr, Invocation, Step, TrapKind, Val, ValType, WasmError, WasmStore, WasmTag};
use makepad_web_wasm::{ExecutionHost, GcStats, HOST_REF_LIMIT};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

crate::js_host::class_group!(pub(crate) WasmClasses {
    module MODULE: "Module", instance INSTANCE: "Instance", memory MEMORY: "Memory",
    table TABLE: "Table", global GLOBAL: "Global", function FUNCTION: "Wasm function handle",
    managed MANAGED: "Wasm GC reference", tag TAG: "Tag", exception EXCEPTION: "Exception",
});

struct MemoryBuffer {
    key: u64,
    buffer_obj: Option<ObjId>,
}

#[derive(Default)]
pub(crate) struct WasmHost {
    pub store: WasmStore,
    pub classes: WasmClasses,
    /// The page realm's prototypes; frames read theirs through [`Self::proto`].
    protos: HashMap<&'static str, ObjId>,
    /// Frame-local prototypes and singleton objects. These move with retired realms.
    pub(crate) realm_protos: HashMap<(RealmId, &'static str), ObjId>,
    pub intrinsics: HashMap<&'static str, ObjId>,
    pub modules: HashMap<usize, Arc<CompiledModule>>,
    pub compiler: Option<crate::wasm_js::Compiler>,
    instances: HashMap<usize, ObjId>,
    // Weak caches. Each resource is released by its wrapper's finalizer.
    externals: HashMap<ExternVal, ObjId>,
    tags: HashMap<usize, (Arc<WasmTag>, ObjId)>,
    js_tags: HashSet<usize>,
    // Memory addresses are dense, reusable store slots. Clear the entry when its wrapper dies.
    buffers: Vec<Option<MemoryBuffer>>,
    // An exposed buffer can outlive its wrapper and the reuse of the memory slot.
    memory_buffer_brand: Option<Atom>,
    next_key: u64,
    buffer_borrows: u64,
    roots: Roots,
    traced: std::cell::RefCell<HashSet<u32>>,
    sweep_pending: bool,
}

#[derive(Default)]
struct Roots {
    // Weak on the JS side. Sweep removes each wrapper before the next Wasm entry.
    wrappers: HashMap<u32, ObjId>,
    suspended: Vec<Val>,
}

impl Roots {
    fn collect(&self, store: &mut WasmStore, active: Option<&Invocation>) {
        if store.gc_stats().live == 0 { return; }
        let mut roots = self.suspended.clone();
        roots.extend(self.wrappers.keys().map(|&id| Val::ExternRef(Some(id))));
        if let Some(call) = active { call.visit_references(|v| roots.push(v)); }
        store.collect_garbage(&roots);
    }
}

struct Execution<'a> {
    vm: &'a mut Vm,
    buffers: &'a mut [Option<MemoryBuffer>],
    borrows: &'a mut u64,
    roots: &'a Roots,
    native_bytes: usize,
}

impl ExecutionHost for Execution<'_> {
    fn allow_growth(&mut self, extra: usize) -> bool {
        let total = self.native_bytes.saturating_add(extra);
        if total > self.vm.budget.max_heap_bytes || self.vm.check_alloc(total).is_err() { return false; }
        self.native_bytes = total;
        true
    }

    fn buffer(&mut self, addr: usize) -> Option<&mut Vec<u8>> {
        *self.borrows += 1;
        self.vm.attached_buffer_vec_mut(self.buffers.get(addr)?.as_ref()?.buffer_obj?)
    }

    fn detach(&mut self, addr: usize) -> Option<Vec<u8>> {
        let state = self.buffers.get_mut(addr)?.as_mut()?;
        let bytes = self.vm.detach_array_buffer_with_key(state.buffer_obj?, state.key)?;
        state.buffer_obj = None;
        self.native_bytes = self.native_bytes.saturating_add(bytes.len());
        Some(bytes)
    }

    fn collect(&mut self, store: &mut WasmStore, active: &Invocation) {
        self.roots.collect(store, Some(active));
    }
}

impl crate::PageSession {
    /// Managed objects in this page's Wasm store and cumulative sweep count.
    pub fn wasm_gc_stats(&self) -> GcStats { self.host.sub.wasm.store.gc_stats() }

    /// Indexed borrows of JS-backed linear memories by Wasm.
    pub fn wasm_buffer_borrows(&self) -> u64 { self.host.sub.wasm.buffer_borrows }
}

pub(crate) fn bound(vm: &mut Vm, target: ObjId, this: JsValue, args: Vec<JsValue>) -> ObjId {
    vm.alloc_bound_fn(Some(vm.realm.function_proto), target, this, args)
}

impl WasmHost {
    pub fn owns_class(&self, class: HostClassId) -> bool { self.classes.contains(class) }
    pub fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        self.roots.collect(&mut self.store, None);
        self.sweep_pending = self.store.gc_stats().live != 0;
        self.traced.get_mut().clear();
        if let Some(brand) = self.memory_buffer_brand { tr.mark_atom(brand); }
        self.trace_values(self.roots.suspended.iter().copied(), tr);
        for &obj in self.protos.values().chain(self.realm_protos.values()).chain(self.intrinsics.values()) { tr.mark_obj(obj); }
        if let Some(compiler) = &self.compiler { compiler.mark_roots(tr); }
    }

    /// Registers the page realm's prototype of `kind` while `WebAssembly` is installed.
    pub(crate) fn install_proto(&mut self, kind: &'static str, proto: ObjId) {
        self.protos.insert(kind, proto);
    }

    /// The page realm's prototype of `kind`, only for installing its members.
    pub(crate) fn bootstrap_root_proto(&self, kind: &str) -> ObjId {
        self.protos[kind]
    }

    /// Takes a frame's copies of the prototypes.
    pub fn install_realm(&mut self, realm: RealmId, cloned: impl Fn(ObjId) -> Option<ObjId>) {
        for (&kind, &root) in &self.protos {
            let key = (realm, kind);
            if let Some(copy) = cloned(root).filter(|&p| p != root) {
                self.realm_protos.insert(key, copy);
            } else {
                self.realm_protos.remove(&key);
            }
        }
    }

    /// The prototype of `kind` in the current realm.
    pub fn proto(&self, vm: &Vm, kind: &str) -> Option<ObjId> {
        let realm = vm.current_realm();
        if realm == RealmId(0) { return self.protos.get(kind).copied(); }
        let (&kind, _) = self.protos.get_key_value(kind)?;
        self.realm_protos.get(&(realm, kind)).copied()
    }

    pub fn managed(&mut self, vm: &mut Vm, value: Val) -> ObjId {
        let Val::ExternRef(Some(id)) = value else { unreachable!() };
        if let Some(&obj) = self.roots.wrappers.get(&id) { return obj; }
        let kind = if self.store.exception(value).is_some() { EXCEPTION } else { MANAGED };
        let obj = self.handle(vm, kind, id as usize, vec![]);
        if kind == MANAGED { vm.set_object_extensible(obj, false); }
        self.roots.wrappers.insert(id, obj);
        obj
    }

    fn is_managed(&self, class: HostClassId) -> bool {
        class == self.classes.managed || class == self.classes.exception
    }

    pub fn managed_value(&self, vm: &Vm, v: JsValue) -> Option<Val> {
        let (class, id) = vm.host_data(v.as_obj()?)?;
        self.is_managed(class).then_some(Val::ExternRef(Some(id as u32)))
    }

    fn trace_values(&self, values: impl IntoIterator<Item=Val>, tr: &mut GcTracer<'_>) {
        self.store.trace_host_references(values, &mut self.traced.borrow_mut(), |v| match v {
            Val::ExternRef(Some(i)) if i < HOST_REF_LIMIT => tr.mark_obj(ObjId(i)),
            Val::ExternRef(Some(i)) => {
                if let Some(&obj) = self.roots.wrappers.get(&i) { tr.mark_obj(obj); }
            }
            Val::FuncRef(Some(f)) => {
                let obj = self.externals.get(&ExternVal::Func(f)).copied()
                    .or_else(|| self.instances.get(&self.store.owner(f)?).copied());
                if let Some(obj) = obj { tr.mark_obj(obj); }
            }
            _ => {}
        });
    }

    pub fn trace_object(&self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        let i = id as usize;
        if class == self.classes.memory {
            if let Some(b) = self.buffers[i].as_ref().unwrap().buffer_obj { tr.mark_obj(b); }
        } else if class == self.classes.table {
            self.trace_values(self.store.tables[i].elements.iter().copied(), tr);
        } else if class == self.classes.global {
            self.trace_values([self.store.globals[i].value], tr);
        } else if class == self.classes.instance {
            self.trace_values(self.store.instances[i].element_references(), tr);
        } else if self.is_managed(class) {
            self.trace_values([Val::ExternRef(Some(id as u32))], tr);
        }
    }

    pub fn finalize_object(&mut self, class: HostClassId, id: u64) {
        let i = id as usize;
        // The first finalizer runs after the complete JS mark (including
        // ephemerons). Sweep once using just the graph reachable from live
        // wrappers. No store entry can interleave with the remaining finalizers.
        if std::mem::take(&mut self.sweep_pending) {
            self.store.sweep_traced(self.traced.get_mut());
        }
        let external = if self.is_managed(class) {
            self.roots.wrappers.remove(&(id as u32));
            return;
        } else if class == self.classes.instance {
            self.instances.remove(&i);
            self.store.release_instance(i);
            return;
        } else if class == self.classes.module {
            self.modules.remove(&i);
            return;
        } else if class == self.classes.tag {
            self.js_tags.remove(&i);
            self.tags.remove(&i);
            return;
        } else if class == self.classes.memory {
            self.buffers[i] = None;
            ExternVal::Memory(i)
        } else if class == self.classes.table { ExternVal::Table(i) }
        else if class == self.classes.global { ExternVal::Global(i) }
        else { ExternVal::Func(i) };
        self.externals.remove(&external);
        self.store.release_external(external);
    }

    pub fn shutdown(&mut self) { *self = Self::default(); }

    pub fn handle(&self, vm: &mut Vm, kind: &str, id: usize, internal: Vec<JsValue>) -> ObjId {
        vm.alloc_host_object(self.proto(vm, kind), self.classes.named(kind), id as u64, internal)
    }

    /// A new `WebAssembly.Module` in the current realm.
    pub fn alloc_module(&mut self, vm: &mut Vm, id: usize, module: Arc<CompiledModule>) -> ObjId {
        self.modules.insert(id, module);
        self.handle(vm, MODULE, id, vec![])
    }

    /// The module `v` is, in any realm.
    pub fn module(&self, vm: &Vm, v: JsValue) -> Option<Arc<CompiledModule>> {
        let (class, id) = vm.host_data(v.as_obj()?)?;
        (class == self.classes.module).then(|| self.modules[&(id as usize)].clone())
    }

    pub fn id(&self, vm: &Vm, v: JsValue, kind: &str) -> Option<usize> {
        let mut obj = v.as_obj()?;
        if kind == FUNCTION {
            let (_, bound_this) = vm.bound_fn_parts(obj)?;
            obj = bound_this.as_obj()?;
        }
        let (class_id, data_id) = vm.host_data(obj)?;
        let id = data_id as usize;
        if kind == FUNCTION && self.externals.get(&ExternVal::Func(id)).copied() != v.as_obj() { return None; }
        (class_id == self.classes.named(kind)).then_some(id)
    }

    pub fn external(&mut self, vm: &mut Vm, ext: ExternVal) -> ObjId {
        if let Some(&obj) = self.externals.get(&ext) { return obj; }
        let obj = match ext {
            ExternVal::Func(f) => {
                let owner = match self.store.owner(f) {
                    Some(i) => self.instances[&i],
                    None => ObjId(self.store.host_id(f).unwrap() as u32),
                };
                let token = self.handle(vm, FUNCTION, f, vec![JsValue::from_obj(owner)]);
                // Native callbacks enter their own realm, including when a parent
                // calls a child frame's export and it throws a Wasm exception.
                let target = if vm.current_realm() == RealmId(0) { self.intrinsics["invoke"] }
                    else { vm.new_native_fn("", 0, invoke, false) };
                let obj = bound(vm, target, JsValue::from_obj(token), vec![]);
                let len = self.store.signature(f).unwrap().params.len();
                let flags = PropFlags(PropFlags::CONFIGURABLE);
                vm.define_value(obj, Atom::LENGTH, JsValue::number(len as f64), flags);
                let name = vm.new_string(&f.to_string());
                vm.define_value(obj, Atom::NAME, name, flags);
                obj
            }
            ExternVal::Memory(i) => {
                self.next_key += 1;
                if i >= self.buffers.len() { self.buffers.resize_with(i + 1, || None); }
                self.buffers[i] = Some(MemoryBuffer { key: self.next_key, buffer_obj: None });
                self.handle(vm, MEMORY, i, vec![])
            }
            ExternVal::Table(i) => self.handle(vm, TABLE, i, vec![]),
            ExternVal::Global(i) => self.handle(vm, GLOBAL, i, vec![]),
        };
        self.externals.insert(ext, obj);
        obj
    }

    pub fn tag(&self, vm: &Vm, v: JsValue) -> Option<Arc<WasmTag>> {
        Some(self.tags.get(&self.id(vm, v, TAG)?)?.0.clone())
    }

    pub fn tag_object(&mut self, vm: &mut Vm, tag: Arc<WasmTag>) -> ObjId {
        // Tag identity is pointer equality. The entry retains the Arc until finalization.
        let id = Arc::as_ptr(&tag) as usize;
        if let Some(&(_, obj)) = self.tags.get(&id) { return obj; }
        let obj = self.handle(vm, TAG, id, vec![]);
        self.tags.insert(id, (tag, obj));
        obj
    }

    pub fn js_tag(&mut self, vm: &mut Vm) -> (Arc<WasmTag>, ObjId) {
        let key = (vm.current_realm(), "JSTag");
        if let Some(&obj) = self.realm_protos.get(&key) {
            return (self.tag(vm, JsValue::from_obj(obj)).expect("rooted JSTag"), obj);
        }
        let tag = Arc::new(WasmTag::new(vec![ValType::ExternRef]));
        let obj = self.tag_object(vm, tag.clone());
        self.js_tags.insert(Arc::as_ptr(&tag) as usize);
        self.realm_protos.insert(key, obj);
        (tag, obj)
    }

    pub fn is_js_tag(&self, tag: &Arc<WasmTag>) -> bool {
        self.js_tags.contains(&(Arc::as_ptr(tag) as usize))
    }

    /// The instance owns its imports and each defined resource. Exported functions and reference
    /// table entries keep the defining instance reachable even after JS drops the Instance.
    pub fn instance(&mut self, vm: &mut Vm, i: usize, mut imports: Vec<JsValue>) -> ObjId {
        let inst = &self.store.instances[i];
        let resources: Vec<_> = inst.memories.iter().copied().map(ExternVal::Memory)
            .chain(inst.tables.iter().copied().map(ExternVal::Table))
            .chain(inst.globals.iter().copied().map(ExternVal::Global)).collect();
        let exports = vm.alloc_ordinary(None);
        imports.insert(0, JsValue::from_obj(exports));
        for ext in resources { imports.push(JsValue::from_obj(self.external(vm, ext))); }
        let obj = self.handle(vm, INSTANCE, i, imports);
        self.instances.insert(i, obj);
        let module = self.store.instances[i].module.clone();
        for e in module.exports() {
            let value = if e.kind == 4 {
                self.tag_object(vm, self.store.instances[i].tag(e.index))
            } else {
                self.external(vm, self.store.instances[i].external(e.kind, e.index))
            };
            let key = vm.atoms.intern(&e.name);
            vm.define_value(exports, key, JsValue::from_obj(value), PropFlags(PropFlags::ENUMERABLE));
        }
        vm.set_object_extensible(exports, false);
        obj
    }

    pub fn buffer(&mut self, vm: &mut Vm, i: usize) -> JsResult<ObjId> {
        let state = self.buffers[i].as_mut().unwrap();
        if let Some(obj) = state.buffer_obj { return Ok(obj); }
        vm.check_block_len(self.store.memories[i].byte_len())?;
        let bytes = self.store.expose_memory(i).ok_or_else(|| vm.type_error("Missing Wasm buffer"))?;
        let obj = vm.new_array_buffer_with_detach_key(bytes, state.key);
        let brand = *self.memory_buffer_brand.get_or_insert_with(|| vm.atoms.new_private("Wasm memory buffer".into()));
        vm.define_value(obj, brand, JsValue::TRUE, PropFlags::NONE);
        state.buffer_obj = Some(obj);
        Ok(obj)
    }

    pub fn is_memory_buffer(&self, vm: &Vm, obj: ObjId) -> bool {
        self.memory_buffer_brand.is_some_and(|brand| vm.own_flags(obj, brand).is_some())
    }

    fn native_bytes(&self) -> usize {
        self.store.native_memory_bytes().saturating_add(self.store.table_bytes())
            .saturating_add(self.store.gc_stats().bytes)
            .saturating_add(self.compiler.as_ref().map_or(0, |c| c.bytes))
    }

    pub fn check_alloc(&self, vm: &mut Vm, extra: usize) -> JsResult<()> {
        let bytes = self.native_bytes().saturating_add(extra);
        if bytes > vm.budget.max_heap_bytes { return Err(vm.range_error("Wasm allocation exceeds heap budget")); }
        vm.check_alloc(bytes)
    }

    fn execution<'a>(&'a mut self, vm: &'a mut Vm) -> (&'a mut WasmStore, Execution<'a>) {
        let native_bytes = self.native_bytes();
        (&mut self.store, Execution { vm, buffers: &mut self.buffers, borrows: &mut self.buffer_borrows,
            roots: &self.roots, native_bytes })
    }

    pub fn initialize(&mut self, vm: &mut Vm, i: usize) -> Result<(), WasmError> {
        let (store, mut host) = self.execution(vm);
        store.initialize_with_host(i, &mut host)
    }

    pub fn grow(&mut self, vm: &mut Vm, i: usize, delta: u64) -> JsResult<Option<u64>> {
        let mem = &self.store.memories[i];
        let size = usize::try_from(delta).ok().and_then(|d| d.checked_mul(makepad_web_wasm::PAGE_SIZE))
            .and_then(|bytes| bytes.checked_add(mem.byte_len()));
        vm.check_block_len(size.unwrap_or(usize::MAX))?;
        let (store, mut host) = self.execution(vm);
        Ok(store.grow_with_host(i, delta, &mut host))
    }

    pub fn error(&self, vm: &mut Vm, error: WasmError) -> JsException {
        let kind = match error {
            WasmError::CompileError(_) => "CompileError",
            WasmError::LinkError(_) => "LinkError",
            WasmError::Trap(TrapKind::BudgetExceeded) => { vm.fuel = 0; return JsException::BudgetExceeded; }
            WasmError::Trap(_) => "RuntimeError",
        };
        let Some(proto) = self.proto(vm, kind) else { return vm.type_error("Missing Wasm realm prototype"); };
        JsException::Thrown(JsValue::from_obj(vm.new_error_with_proto(proto, kind, &error.to_string())))
    }
}

pub(crate) fn host<T>(cx: &mut JsContext, f: impl FnOnce(&mut Vm, &mut WasmHost) -> JsResult<T>) -> JsResult<T> {
    with_host(cx, |vm, h: &mut WebHost| f(vm, &mut h.sub.wasm))
}

pub(crate) fn run(cx: &mut JsContext, addr: FuncAddr, args: &[Val]) -> JsResult<Vec<Val>> {
    let mut call = host(cx, |vm, h| Invocation::new(&h.store, addr, args).map_err(|e| match e {
        WasmError::Trap(TrapKind::HostException) => vm.type_error("Incompatible Wasm arguments"),
        _ => h.error(vm, e),
    }))?;
    loop {
        let step = host(cx, |vm, h| {
            let mut fuel = vm.fuel;
            let (store, mut execution) = h.execution(vm);
            let result = call.run_with_host(store, &mut fuel, &mut execution);
            vm.fuel = fuel;
            Ok(result)
        })?;
        let step = match step {
            Ok(step) => step,
            Err(error) => {
                let Some(exn) = call.uncaught() else { return host(cx, |vm, h| Err(h.error(vm, error))); };
                let value = host(cx, |_, h| {
                    let (tag, payload) = h.store.exception(exn).unwrap();
                    Ok(if h.is_js_tag(tag) { payload[0] } else { exn })
                })?;
                return Err(JsException::Thrown(to_js(cx, value)?));
            }
        };
        let Step::Host { id, args, signature } = step else {
            let Step::Done(values) = step else { unreachable!() };
            return Ok(values);
        };
        let mark = cx.root_mark();
        let base = host(cx, |vm, h| {
            for owner in call.frame_owners() { vm.temp_roots.push(JsValue::from_obj(h.instances[&owner])); }
            let roots = &mut h.roots.suspended;
            let base = roots.len();
            call.visit_references(|v| roots.push(v));
            roots.extend(args.iter().copied().filter(|v| v.ty().is_ref()));
            Ok(base)
        })?;
        let result = (|| {
            let mut params = Vec::with_capacity(args.len());
            for v in args {
                let value = to_js(cx, v)?;
                params.push(cx.root(value));
            }
            if signature.results.contains(&makepad_web_wasm::ValType::V128) {
                return Err(cx.vm.type_error("v128 cannot cross the JavaScript boundary"));
            }
            let answer = cx.call(JsValue::from_obj(ObjId(id as u32)), JsValue::UNDEFINED, &params)?;
            cx.root(answer);
            let results = match signature.results.as_slice() {
                [] => vec![],
                &[ty] => vec![from_js(cx, answer, ty)?],
                types => from_iterable(cx, answer, types)?,
            };
            host(cx, |vm, h| call.resume(&results).map_err(|e| h.error(vm, e)))
        })();
        let result = match result {
            Err(JsException::Thrown(v)) => {
                cx.root(v);
                resume_throw(cx, &mut call, v)
            }
            other => other,
        };
        host(cx, |_, h| { h.roots.suspended.truncate(base); Ok(()) })?;
        cx.root_reset(mark);
        result?;
    }
}

fn resume_throw(cx: &mut JsContext, call: &mut Invocation, thrown: JsValue) -> JsResult<()> {
    let exception = host(cx, |vm, h| Ok(h.managed_value(vm, thrown).filter(|&v| h.store.exception(v).is_some())))?;
    let value = if let Some(exn) = exception { exn } else {
        let payload = from_js(cx, thrown, ValType::ExternRef)?;
        host(cx, |vm, h| {
            let (tag, _) = h.js_tag(vm);
            h.store.new_exception(tag, vec![payload]).map_err(|e| h.error(vm, e))
        })?
    };
    host(cx, |vm, h| match call.resume_throw(&mut h.store, value) {
        Ok(()) => Ok(()),
        Err(WasmError::Trap(TrapKind::UncaughtException)) => Err(JsException::Thrown(thrown)),
        Err(e) => Err(h.error(vm, e)),
    })
}

pub(crate) fn invoke(cx: &mut JsContext, token: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (addr, ty) = host(cx, |vm, h| {
        let Some((class_id, data_id)) = token.as_obj().and_then(|o| vm.host_data(o))
            else { return Err(vm.type_error("Expected Wasm function")); };
        if class_id != h.classes.function { return Err(vm.type_error("Expected Wasm function")); }
        let addr = data_id as usize;
        Ok((addr, h.store.signature(addr).unwrap().clone()))
    })?;
    if ty.results.contains(&makepad_web_wasm::ValType::V128) || ty.params.contains(&makepad_web_wasm::ValType::V128) {
        return Err(cx.vm.type_error("v128 cannot cross the JavaScript boundary"));
    }
    let mut params = Vec::with_capacity(ty.params.len());
    for (i, &ty) in ty.params.iter().enumerate() { params.push(from_js(cx, arg(args, i), ty)?); }
    let results = run(cx, addr, &params)?;
    match results.as_slice() {
        [] => Ok(JsValue::UNDEFINED),
        &[v] => to_js(cx, v),
        _ => {
            let mut values = Vec::with_capacity(results.len());
            for v in results { let js = to_js(cx, v)?; values.push(cx.root(js)); }
            Ok(JsValue::from_obj(cx.vm.new_array(values)))
        }
    }
}
