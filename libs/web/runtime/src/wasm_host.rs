//! Store addresses are owned by GC wrappers. A suspended interpreter roots its frames and
//! reference operands across JavaScript calls. The store is borrowed only while executing Wasm.
use crate::js_host::{arg, with_host, WebHost};
use crate::wasm_js::{from_js, to_js};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsException, JsValue, ObjId, ObjectKind, PropFlags};
use makepad_web_wasm::{CompiledModule, ExternVal, FuncAddr, Invocation, Step, TrapKind, Val, WasmError, WasmStore};
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) const MODULE: &str = "Module";
pub(crate) const INSTANCE: &str = "Instance";
pub(crate) const MEMORY: &str = "Memory";
pub(crate) const GLOBAL: &str = "Global";
pub(crate) const TABLE: &str = "Table";
pub(crate) const FUNCTION: &str = "Wasm function handle";

struct MemoryBuffer {
    key: u64,
    buffer_obj: Option<ObjId>,
    swapped: bool,
}

#[derive(Default)]
pub(crate) struct WasmHost {
    pub store: WasmStore,
    pub classes: HashMap<&'static str, HostClassId>,
    pub protos: HashMap<&'static str, ObjId>,
    pub intrinsics: HashMap<&'static str, ObjId>,
    pub modules: HashMap<usize, Arc<CompiledModule>>,
    instances: HashMap<usize, ObjId>,
    // Weak caches. Each resource is released by its wrapper's finalizer.
    externals: HashMap<ExternVal, ObjId>,
    buffers: HashMap<usize, MemoryBuffer>,
    next_key: u64,
    // These allocations live outside the JS heap until memory.buffer is requested.
    native_memory_bytes: usize,
}

pub(crate) fn bound(vm: &mut Vm, target: ObjId, this: JsValue, args: Vec<JsValue>) -> ObjId {
    vm.alloc_object(Some(vm.realm.function_proto), ObjectKind::BoundFn { target, bound_this: this, bound_args: args })
}

impl WasmHost {
    pub fn owns_class(&self, class: HostClassId) -> bool { self.classes.values().any(|&c| c == class) }
    pub fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        for &obj in self.protos.values().chain(self.intrinsics.values()) { tr.mark_obj(obj); }
    }

    fn reference(&self, val: Val) -> Option<ObjId> {
        match val {
            Val::ExternRef(Some(i)) => Some(ObjId(i)),
            Val::FuncRef(Some(f)) => self.externals.get(&ExternVal::Func(f)).copied()
                .or_else(|| self.instances.get(&self.store.owner(f)?).copied()),
            _ => None,
        }
    }

    pub fn trace_object(&self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        let i = id as usize;
        let mut mark = |v| { if let Some(obj) = self.reference(v) { tr.mark_obj(obj); } };
        if class == self.classes[MEMORY] {
            if let Some(b) = self.buffers[&i].buffer_obj { tr.mark_obj(b); }
        } else if class == self.classes[TABLE] {
            for &v in &self.store.tables[i].elements { mark(v); }
        } else if class == self.classes[GLOBAL] {
            mark(self.store.globals[i].value);
        } else if class == self.classes[INSTANCE] {
            self.store.instances[i].element_references().for_each(mark);
        }
    }

    pub fn finalize_object(&mut self, class: HostClassId, id: u64) {
        let i = id as usize;
        let external = if class == self.classes[INSTANCE] {
            self.instances.remove(&i);
            self.store.release_instance(i);
            return;
        } else if class == self.classes[MODULE] {
            self.modules.remove(&i);
            return;
        } else if class == self.classes[MEMORY] {
            if self.buffers.remove(&i).unwrap().buffer_obj.is_none() {
                self.native_memory_bytes -= self.store.memories[i].bytes.len();
            }
            ExternVal::Memory(i)
        } else if class == self.classes[TABLE] { ExternVal::Table(i) }
        else if class == self.classes[GLOBAL] { ExternVal::Global(i) }
        else { ExternVal::Func(i) };
        self.externals.remove(&external);
        self.store.release_external(external);
    }

    pub fn shutdown(&mut self) { *self = Self::default(); }

    pub fn handle(&self, vm: &mut Vm, kind: &str, id: usize, internal: Vec<JsValue>) -> ObjId {
        vm.alloc_object(self.protos.get(kind).copied(), ObjectKind::Host {
            class_id: self.classes[kind], data_id: id as u64, internal,
        })
    }

    pub fn id(&self, vm: &Vm, v: JsValue, kind: &str) -> Option<usize> {
        let mut obj = v.as_obj()?;
        if kind == FUNCTION {
            let ObjectKind::BoundFn { bound_this, target, .. } = vm.heap.obj(obj).kind else { return None };
            if target != self.intrinsics["invoke"] { return None; }
            obj = bound_this.as_obj()?;
        }
        match vm.heap.obj(obj).kind {
            ObjectKind::Host { class_id, data_id, .. } if class_id == self.classes[kind] => Some(data_id as usize),
            _ => None,
        }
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
                let obj = bound(vm, self.intrinsics["invoke"], JsValue::from_obj(token), vec![]);
                let len = self.store.signature(f).unwrap().params.len();
                let flags = PropFlags(PropFlags::CONFIGURABLE);
                vm.define_value(obj, Atom::LENGTH, JsValue::number(len as f64), flags);
                let name = vm.new_string(&f.to_string());
                vm.define_value(obj, Atom::NAME, name, flags);
                obj
            }
            ExternVal::Memory(i) => {
                self.native_memory_bytes += self.store.memories[i].bytes.len();
                self.next_key += 1;
                self.buffers.insert(i, MemoryBuffer { key: self.next_key, buffer_obj: None, swapped: false });
                self.handle(vm, MEMORY, i, vec![])
            }
            ExternVal::Table(i) => self.handle(vm, TABLE, i, vec![]),
            ExternVal::Global(i) => self.handle(vm, GLOBAL, i, vec![]),
        };
        self.externals.insert(ext, obj);
        obj
    }

    /// The instance owns its imports and each defined resource. Exported functions and reference
    /// table entries keep the defining instance reachable even after JS drops the Instance.
    pub fn instance(&mut self, vm: &mut Vm, i: usize, mut imports: Vec<JsValue>) -> ObjId {
        let inst = &self.store.instances[i];
        let resources: Vec<_> = inst.memories.iter().copied().map(ExternVal::Memory)
            .chain(inst.tables.iter().copied().map(ExternVal::Table))
            .chain(inst.globals.iter().copied().map(ExternVal::Global)).collect();
        let exports = vm.alloc_object(None, ObjectKind::Ordinary);
        imports.insert(0, JsValue::from_obj(exports));
        for ext in resources { imports.push(JsValue::from_obj(self.external(vm, ext))); }
        let obj = self.handle(vm, INSTANCE, i, imports);
        self.instances.insert(i, obj);
        let module = self.store.instances[i].module.clone();
        for e in module.exports() {
            let ext = self.store.instances[i].external(e.kind, e.index);
            let value = self.external(vm, ext);
            let key = vm.atoms.intern(&e.name);
            vm.define_value(exports, key, JsValue::from_obj(value), PropFlags(PropFlags::ENUMERABLE));
        }
        vm.heap.obj_mut(exports).set_extensible(false);
        obj
    }

    pub fn buffer(&mut self, vm: &mut Vm, i: usize) -> ObjId {
        let state = self.buffers.get_mut(&i).unwrap();
        *state.buffer_obj.get_or_insert_with(|| {
            let bytes = std::mem::take(&mut self.store.memories[i].bytes);
            self.native_memory_bytes -= bytes.len();
            vm.new_array_buffer_with_detach_key(bytes, state.key)
        })
    }

    pub fn check_alloc(&self, vm: &mut Vm, extra: usize) -> JsResult<()> {
        vm.check_alloc(self.native_memory_bytes.saturating_add(extra))
    }

    /// No JS runs inside this closure. Restore ownership before propagating its result, including
    /// on traps and before every import. Re-entry takes a fresh snapshot of the current buffers.
    pub fn in_store<T>(&mut self, vm: &mut Vm, f: impl FnOnce(&mut WasmStore, &mut Vm) -> T) -> JsResult<T> {
        let mut valid = true;
        for (&i, state) in &mut self.buffers {
            if let Some(obj) = state.buffer_obj {
                state.swapped = vm.swap_array_buffer_with_key(obj, state.key, &mut self.store.memories[i].bytes);
                valid &= state.swapped;
            }
        }
        let result = valid.then(|| f(&mut self.store, vm));
        self.native_memory_bytes = 0;
        for (&i, state) in &mut self.buffers {
            let mem = &mut self.store.memories[i];
            if std::mem::take(&mut mem.grown) {
                if let Some(obj) = state.buffer_obj.take() {
                    valid &= vm.detach_array_buffer_with_key(obj, state.key).is_some();
                }
            } else if state.swapped {
                valid &= vm.swap_array_buffer_with_key(state.buffer_obj.unwrap(), state.key, &mut mem.bytes);
            }
            state.swapped = false;
            if state.buffer_obj.is_none() { self.native_memory_bytes += mem.bytes.len(); }
        }
        result.filter(|_| valid).ok_or_else(|| vm.type_error("Wasm memory buffer is no longer attached to its owner"))
    }

    pub fn grow(&mut self, vm: &mut Vm, i: usize, delta: u32) -> JsResult<Option<u32>> {
        let native_bytes = self.native_memory_bytes;
        self.in_store(vm, |store, vm| {
            store.grow_memory(i, delta, |extra| vm.check_alloc(native_bytes.saturating_add(extra)).is_ok())
        })
    }

    pub fn error(&self, vm: &mut Vm, error: WasmError) -> JsException {
        let kind = match error {
            WasmError::CompileError(_) => "CompileError",
            WasmError::LinkError(_) => "LinkError",
            WasmError::Trap(TrapKind::BudgetExceeded) => { vm.fuel = 0; return JsException::BudgetExceeded; }
            WasmError::Trap(_) => "RuntimeError",
        };
        JsException::Thrown(JsValue::from_obj(vm.new_error_with_proto(self.protos[kind], kind, &error.to_string())))
    }
}

pub(crate) fn host<T>(cx: &mut JsContext, f: impl FnOnce(&mut Vm, &mut WasmHost) -> JsResult<T>) -> JsResult<T> {
    with_host(cx, |vm, h: &mut WebHost| f(vm, &mut h.sub.wasm))
}

pub(crate) fn run(cx: &mut JsContext, addr: FuncAddr, args: &[Val]) -> JsResult<Vec<Val>> {
    let mut call = host(cx, |vm, h| Invocation::new(&h.store, addr, args).map_err(|e| h.error(vm, e)))?;
    loop {
        let step = host(cx, |vm, h| {
            let mut native_bytes = h.native_memory_bytes;
            let result = h.in_store(vm, |store, vm| {
                let mut fuel = vm.fuel;
                let result = call.run(store, &mut fuel, |extra| {
                    let total = native_bytes.saturating_add(extra);
                    if vm.check_alloc(total).is_err() { return false; }
                    native_bytes = total;
                    true
                });
                vm.fuel = fuel;
                result
            })?;
            result.map_err(|e| h.error(vm, e))
        })?;
        let Step::Host { id, args, signature } = step else {
            let Step::Done(values) = step else { unreachable!() };
            return Ok(values);
        };
        let mark = cx.root_mark();
        let result = (|| {
            host(cx, |vm, h| {
                for owner in call.frame_owners() { vm.temp_roots.push(JsValue::from_obj(h.instances[&owner])); }
                let mut pin = |v| {
                    if let Some(obj) = h.reference(v) { vm.temp_roots.push(JsValue::from_obj(obj)); }
                };
                call.visit_references(&mut pin);
                args.iter().copied().for_each(pin);
                Ok(())
            })?;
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
            let mut results = Vec::with_capacity(signature.results.len());
            match signature.results.as_slice() {
                [] => {}
                &[ty] => results.push(from_js(cx, answer, ty)?),
                types => {
                    // The iterator helper resets its temporary roots after every step. Keep
                    // yielded values in a traced object until all JS conversions have finished.
                    let saved = cx.vm.new_array(vec![]);
                    cx.root(JsValue::from_obj(saved));
                    let mut count = 0usize;
                    crate::web_apis::for_each_iterable(cx, answer, |cx, v| {
                        if count < types.len() {
                            if let ObjectKind::Array { elements, len, .. } = &mut cx.vm.heap.obj_mut(saved).kind {
                                elements.push(v);
                                *len += 1;
                            }
                        }
                        count += 1;
                        Ok(())
                    })?;
                    if count != types.len() { return Err(cx.vm.type_error("Wrong number of Wasm results")); }
                    for (i, &ty) in types.iter().enumerate() {
                        let ObjectKind::Array { elements, .. } = &cx.vm.heap.obj(saved).kind else { unreachable!() };
                        results.push(from_js(cx, elements[i], ty)?);
                    }
                }
            }
            host(cx, |vm, h| call.resume(&results).map_err(|e| h.error(vm, e)))
        })();
        cx.root_reset(mark);
        result?;
    }
}

pub(crate) fn invoke(cx: &mut JsContext, token: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (addr, ty) = host(cx, |vm, h| {
        let Some(ObjectKind::Host { class_id, data_id, .. }) = token.as_obj().map(|o| &vm.heap.obj(o).kind)
            else { return Err(vm.type_error("Expected Wasm function")); };
        if *class_id != h.classes[FUNCTION] { return Err(vm.type_error("Expected Wasm function")); }
        let addr = *data_id as usize;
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
