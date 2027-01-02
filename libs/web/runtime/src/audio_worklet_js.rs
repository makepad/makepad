//! An AudioWorkletGlobalScope owns one JS heap and its processor definitions. Only Rust
//! samples, module sources and structured messages cross the boundary to the audio graph.
use crate::js_host::{accessor, arg, field, method, own};
use crate::messaging_js::{transfer_arg, PortEnvelope, PortHub, MAX_PORT_TASKS_PER_TURN};
use crate::structured_wire::{PortId, WireNode, WirePayload, WireValue, MAX_WIRE_BYTES, MAX_WIRE_DEPTH, MAX_WIRE_NODES};
use crate::web_apis::for_each_iterable;
use makepad_js::error::JsResult;
use makepad_js::module::ModuleStatus;
use makepad_js::object::TypedArrayKind;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassDef, HostClassId, HostTraceHook, JsBudget, JsContext,
    JsException, JsRuntime, JsValue, ModuleHooks, ModuleId, ObjId, ObjectClass, PropFlags};
use makepad_web_audio::{AutomationRate, WorkletParameter};
use makepad_web_net::Url;
use std::collections::{HashMap, HashSet};
use std::sync::{atomic::AtomicBool, Arc, Mutex};
type Registration = (String, Vec<WorkletParameter>);
/// The processors the page may construct, with their parameter descriptors.
pub(crate) type Registry = Arc<Mutex<HashMap<String, Vec<WorkletParameter>>>>;
type LoadError = (String, String);

/// An errored processor (its constructor or `process()` threw, or its options did not clone):
/// the page fires `processorerror` at the node that owns `instance`.
pub(crate) struct ProcessorFault { pub instance: u64, pub message: String, pub filename: String, pub lineno: u32, pub colno: u32 }

/// Where a realm reports processor faults: the page drains `list` in its next turn, which
/// `wake` asks for (the realm may run on the worklet thread).
#[derive(Clone, Default)]
pub(crate) struct FaultSink { pub list: Arc<Mutex<Vec<ProcessorFault>>>, pub wake: Option<crate::WakeFn> }

impl FaultSink {
    fn push(&self, fault: ProcessorFault) {
        self.list.lock().unwrap_or_else(|e| e.into_inner()).push(fault);
        if let Some(wake) = &self.wake { wake(); }
    }
}

// The top frame of an error's `stack` (`    at name (file:line)`).
fn top_frame(stack: &str) -> Option<(String, u32)> {
    let line = stack.lines().find(|l| l.trim_start().starts_with("at "))?;
    let (file, line) = line.rsplit_once('(')?.1.strip_suffix(')')?.rsplit_once(':')?;
    Some((file.to_owned(), line.parse().ok().filter(|&n| n > 0)?))
}
pub(super) struct Realm {
    js: JsRuntime,
    host: State,
    modules: HashMap<String, ModuleId>,
    /// Set when the context closes: script is aborted then, which is no processor error.
    stop: Option<Arc<AtomicBool>>,
}

struct State {
    hub: Arc<PortHub>,
    sample_rate: f32,
    /// The context's render quantum (`renderQuantumSize`).
    quantum: usize,
    frame: u64,
    delivery_frame: Option<u64>,
    constructors: HashMap<String, JsValue>,
    /// The module URL each processor name was registered from (a fault's `filename`).
    sources: HashMap<String, String>,
    faults: FaultSink,
    /// Registrations outside a module evaluation (from a message handler) reach the page here.
    registry: Registry,
    loading: bool,
    /// Wakes the realm's thread when one of its ports has a message (idle delivery).
    wake: Option<crate::WakeFn>,
    registrations: Vec<Registration>,
    processors: HashMap<u64, Instance>,
    pending_port: Option<JsValue>,
    port_class: HostClassId,
    port_proto: ObjId,
    dispatch: JsValue,
    map_set: JsValue,
    set_add: JsValue,
    /// `DOMException` and `QuotaExceededError`, with the former's prototype.
    exception_ctors: [JsValue; 2],
    exception_proto: ObjId,
    ports: HashMap<u64, (PortId, ObjId, bool)>,
    next_port: u64,
}

struct Instance {
    object: JsValue,
    port_token: u64,
    quantum: Option<Quantum>,
    source: String,
}

impl HostTraceHook for State {
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> { Some(self) }
    fn mark_host_roots(&mut self, tr: &mut GcTracer<'_>) {
        tr.mark_obj(self.port_proto);
        tr.mark_obj(self.exception_proto);
        for v in self.exception_ctors { tr.mark_value(v); }
        for v in [self.dispatch, self.map_set, self.set_add].into_iter()
            .chain(self.constructors.values().copied()).chain(self.pending_port) { tr.mark_value(v); }
        for inst in self.processors.values() {
            tr.mark_value(inst.object);
            if let Some(q) = &inst.quantum { for v in q.arguments { tr.mark_value(v); } }
        }
        for &(id, obj, started) in self.ports.values() { if started && (self.hub.is_entangled(id) || self.hub.has_ready(id)) { tr.mark_obj(obj); } }
    }
    fn trace_host_object(&mut self, _: HostClassId, _: u64, _: &mut GcTracer<'_>) {}
    fn finalize_host_object(&mut self, class: HostClassId, token: u64) {
        if class == self.port_class { self.close(token); }
    }
}

impl State {
    fn close(&mut self, token: u64) {
        if let Some((id, _, _)) = self.ports.remove(&token) { self.hub.close(id); }
    }
}

impl Drop for State {
    fn drop(&mut self) { for (_, (id, _, _)) in self.ports.drain() { self.hub.close(id); } }
}

fn state<'a>(cx: &'a mut JsContext) -> &'a mut State {
    cx.host.as_deref_mut().and_then(|h| h.as_any_mut()).and_then(|h| h.downcast_mut()).expect("audio worklet host")
}

/// Throws a `DOMException` of the worklet scope (`QuotaExceededError` is its derived interface).
fn exception(cx: &mut JsContext, name: &str, message: &str) -> JsException {
    match new_exception(cx, name, message) {
        Ok(value) => JsException::Thrown(value),
        Err(error) => error,
    }
}

fn new_exception(cx: &mut JsContext, name: &str, message: &str) -> JsResult<JsValue> {
    let quota = name == "QuotaExceededError";
    let ctor = state(cx).exception_ctors[usize::from(quota)];
    let message = cx.vm.new_string(message);
    let message = cx.root(message);
    let second = if quota { JsValue::UNDEFINED } else { cx.vm.new_string(name) };
    let second = cx.root(second);
    cx.construct(ctor, &[message, second], ctor)
}

/// Whether `o` inherits from the scope's `DOMException`.
fn is_dom_exception(cx: &mut JsContext, o: ObjId) -> bool {
    let proto = state(cx).exception_proto;
    let mut next = cx.vm.object_proto(o);
    while let Some(p) = next {
        if p == proto { return true; }
        next = cx.vm.object_proto(p);
    }
    false
}

// Keep delivery private. Listener records are weakly keyed by their MessagePort; assigning
// onmessage implicitly starts the port, while addEventListener requires an explicit start().
const PORT_SCOPE: &str = include_str!("../../audio/src/worklet_global.js");

impl Realm {
    /// `shared` is the realm side of `AudioWorklet.port`: the global `port`.
    pub(super) fn new(sample_rate: f32, quantum: usize, hub: Arc<PortHub>, fuel: u64, faults: FaultSink, wake: Option<crate::WakeFn>,
        shared: PortId, registry: Registry, cross_origin_isolated: bool) -> Result<Self, String> {
        let mut js = JsRuntime::with_budget(JsBudget { enable_shared_array_buffer: cross_origin_isolated, ..JsBudget::default() });
        let dispatch = js.eval(PORT_SCOPE, "audio-worklet-scope").map_err(|e| js.describe_exception(&e))?;
        let port_class = js.register_host_class(HostClassDef { name: "MessagePort".into() });
        let (port_proto, map_set, set_add, exception_ctors, exception_proto) = js.with_context(None, |cx| {
            let vm = &mut *cx.vm;
            let g = vm.global;
            let port = own(vm, g, "MessagePort").as_obj().unwrap();
            let proto = own(vm, port, "prototype").as_obj().unwrap();
            method(vm, proto, "postMessage", 1, post_message);
            method(vm, proto, "start", 0, |cx, t, _| {
                let key = port_token(cx, t)?;
                let h = state(cx);
                if let Some(entry) = h.ports.get_mut(&key) { entry.2 = true; h.hub.set_enabled(entry.0, true); }
                Ok(JsValue::UNDEFINED)
            });
            method(vm, proto, "close", 0, |cx, t, _| {
                let key = port_token(cx, t)?;
                state(cx).close(key);
                Ok(JsValue::UNDEFINED)
            });
            let ctor = vm.new_native_fn("AudioWorkletProcessor", 0, processor_base, true);
            let processor = vm.new_object();
            vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(processor), PropFlags::NONE);
            vm.define_value(processor, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
            field(vm, g, "AudioWorkletProcessor", JsValue::from_obj(ctor));
            method(vm, g, "registerProcessor", 2, register);
            field(vm, g, "self", JsValue::from_obj(g));
            accessor(vm, g, "currentFrame", Some(|cx, _, _| Ok(JsValue::number(state(cx).frame as f64))), None);
            accessor(vm, g, "currentTime", Some(|cx, _, _| {
                let h = state(cx);
                Ok(JsValue::number(h.frame as f64 / f64::from(h.sample_rate)))
            }), None);
            accessor(vm, g, "sampleRate", Some(|cx, _, _| Ok(JsValue::number(f64::from(state(cx).sample_rate)))), None);
            accessor(vm, g, "renderQuantumSize", Some(|cx, _, _| Ok(JsValue::number(state(cx).quantum as f64))), None);
            let exception_ctors = [own(vm, g, "DOMException"), own(vm, g, "QuotaExceededError")];
            let exception_proto = own(vm, exception_ctors[0].as_obj().unwrap(), "prototype").as_obj().unwrap();
            Ok((proto, own(vm, vm.realm.collection_protos[0], "set"), own(vm, vm.realm.collection_protos[1], "add"), exception_ctors, exception_proto))
        }).map_err(|e| js.describe_exception(&e))?;
        js.set_module_hooks(Some(ModuleHooks {
            dynamic_import: |cx, _, _| Err(cx.vm.type_error("Dynamic import is unavailable in a worklet")),
            init_import_meta: |cx, id, meta| {
                let url = cx.vm.modules[id.0 as usize].url.clone();
                let url = cx.vm.new_string_rc(url);
                field(cx.vm, meta, "url", url);
                Ok(())
            },
        }));
        js.set_budget(JsBudget { ops_remaining: fuel, ..js.budget() });
        js.set_console_hook(Some(Box::new(|level, msg| eprintln!("[AudioWorklet {level}] {msg}"))));
        let host = State { hub, sample_rate, quantum, frame: 0, delivery_frame: None, constructors: HashMap::new(), sources: HashMap::new(), faults, registry, loading: false, wake, registrations: Vec::new(),
            processors: HashMap::new(), pending_port: None, port_class, port_proto, ports: HashMap::new(),
            next_port: 0, dispatch, map_set, set_add, exception_ctors, exception_proto };
        let mut realm = Self { js, host, modules: HashMap::new(), stop: None };
        realm.js.with_context(Some(&mut realm.host), |cx| {
            let port = adopt(cx, shared).1;
            let g = cx.vm.global;
            field(cx.vm, g, "port", port);
            Ok(())
        }).map_err(|e| realm.js.describe_exception(&e))?;
        Ok(realm)
    }

    /// A turn of the realm's event loop between render quanta: its ports' messages. `frame` is
    /// the context's current frame when the caller knows it (`currentFrame` while idle).
    pub(super) fn tick(&mut self, frame: Option<u64>) {
        // A known frame is a quantum boundary (the offline page turn): the checkpoint is due.
        if let Some(f) = frame {
            self.host.frame = self.host.frame.max(f);
            if self.js.has_pending_microtasks() { let _ = self.js.run_microtasks(Some(&mut self.host)); }
        }
        let h = &self.host;
        if !h.ports.values().any(|&(id, _, started)| started && h.hub.has_ready(id)) { return; }
        let _ = deliver_messages(&mut self.js, &mut self.host);
        // More than one turn's share waits for the next wake.
        let h = &self.host;
        if h.ports.values().any(|&(id, _, started)| started && h.hub.has_ready(id)) {
            if let Some(wake) = &h.wake { wake(); }
        }
    }

    pub(super) fn set_abort(&mut self, stop: Arc<AtomicBool>) {
        self.stop = Some(stop.clone());
        self.js.set_abort_flag(Some(stop));
    }

    fn error(&mut self, e: JsException) -> LoadError {
        let JsException::Thrown(v) = e else { return ("AbortError".into(), "Audio worklet exceeded its execution budget".into()) };
        self.js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark(); cx.root(v);
            let name = if v.is_object() { cx.get_named(v, "name")? } else { JsValue::UNDEFINED };
            let name = name.as_str_id().map_or_else(|| "Error".into(), |s| cx.vm.str_of(s).to_string());
            let msg = cx.to_string(v)?.to_string();
            cx.root_reset(mark); Ok((name, msg))
        }).unwrap_or_else(|_| ("Error".into(), "Audio worklet threw an exception".into()))
    }

    pub(super) fn load_graph(&mut self, source: &str, url: &str,
        mut fetch: impl FnMut(&str) -> Result<(String, String), String>) -> Result<Vec<Registration>, LoadError> {
        let network = |msg: String| ("AbortError".to_owned(), msg);
        let (root, requests) = if let Some(&id) = self.modules.get(url) { (id, Vec::new()) } else {
            self.js.compile_module(source, url).map_err(|e| self.error(e))?
        };
        let mut fresh = HashMap::from([(url.to_owned(), root)]);
        let mut pending = vec![(root, url.to_owned(), requests)];
        while let Some((parent, base, requests)) = pending.pop() {
            let base = Url::parse(&base).map_err(|e| network(e.to_string()))?;
            for (i, request) in requests.iter().enumerate() {
                if !self.js.module_request_attributes(parent)[i].is_empty() {
                    return Err(("TypeError".into(), "Unsupported worklet module import attributes".into()));
                }
                let requested = crate::import_map::ImportMap::default().resolve(request, &base, None).map_err(network)?.to_string();
                let dep = if let Some(&id) = fresh.get(&requested).or_else(|| self.modules.get(&requested)) { id } else {
                    let (text, final_url) = fetch(&requested).map_err(network)?;
                    let id = if let Some(&id) = fresh.get(&final_url).or_else(|| self.modules.get(&final_url)) { id } else {
                        let (id, deps) = self.js.compile_module(&text, &final_url).map_err(|e| self.error(e))?;
                        fresh.insert(final_url.clone(), id);
                        pending.push((id, final_url, deps));
                        id
                    };
                    fresh.insert(requested, id);
                    id
                };
                self.js.set_module_dependency(parent, i, dep);
            }
        }
        self.js.link_module(root, Some(&mut self.host)).map_err(|e| self.error(e))?;
        self.modules.extend(fresh);
        self.host.loading = true;
        let result = (|| {
            self.js.evaluate_module(root, Some(&mut self.host))?;
            self.js.run_microtasks(Some(&mut self.host))?;
            self.js.with_context(Some(&mut self.host), |cx| {
                let rec = &cx.vm.modules[root.0 as usize];
                if let Some(e) = rec.eval_error { return Err(JsException::Thrown(e)); }
                if rec.status != ModuleStatus::Evaluated { return Err(cx.vm.type_error("Worklet module evaluation is pending")); }
                Ok(())
            })
        })();
        self.host.loading = false;
        if let Err(e) = result {
            for (name, _) in self.host.registrations.drain(..) { self.host.constructors.remove(&name); }
            return Err(self.error(e));
        }
        for (name, _) in &self.host.registrations { self.host.sources.insert(name.clone(), url.to_owned()); }
        Ok(std::mem::take(&mut self.host.registrations))
    }

    /// Constructs processor `id` at the context's current `frame` (its `currentFrame`).
    pub(super) fn create(&mut self, id: u64, name: &str, options: WirePayload, port: PortId, frame: u64) -> Result<(), String> {
        self.host.frame = self.host.frame.max(frame);
        let ctor = *self.host.constructors.get(name).ok_or("Unknown audio worklet processor")?;
        let source = self.host.sources.get(name).cloned().unwrap_or_default();
        let res = self.js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            let (port_token, wrapper) = adopt(cx, port);
            cx.root(wrapper);
            let options = decode(cx, options)?.0;
            cx.root(options);
            state(cx).pending_port = Some(wrapper);
            let object = cx.construct(ctor, &[options], ctor)?;
            let called_base = state(cx).pending_port.is_none();
            if called_base && state(cx).processors.values().any(|p| p.object == object) {
                return Err(cx.vm.type_error("the constructor returned another node's processor"));
            }
            // A constructor may return a processor it built before (a singleton) without calling
            // its base: this instance's port then goes unused.
            let port_token = if state(cx).pending_port.take().is_some() { state(cx).close(port_token); 0 } else { port_token };
            state(cx).processors.insert(id, Instance { object, port_token, quantum: None, source: source.clone() });
            cx.root_reset(mark);
            Ok(())
        });
        self.host.pending_port = None;
        if let Err(e) = res {
            self.host.hub.close(port);
            return Err(self.fault(id, e, source));
        }
        Ok(())
    }

    pub(super) fn remove(&mut self, id: u64) {
        if let Some(p) = self.host.processors.remove(&id) { self.host.close(p.port_token); }
    }

    // W3C: a processor whose `process()` threw is errored: it is dropped, renders silence and
    // the node gets `processorerror`.
    fn fail(&mut self, id: u64, e: JsException) {
        let source = self.host.processors.get(&id).map(|p| p.source.clone()).unwrap_or_default();
        self.remove(id);
        self.fault(id, e, source);
    }

    /// Records the fault for the page and returns its message. A thrown value without a stack
    /// is placed at the start of the processor's module.
    fn fault(&mut self, instance: u64, e: JsException, source: String) -> String {
        let (message, stack) = match e {
            JsException::Thrown(v) => self.js.with_context(Some(&mut self.host), |cx| {
                let mark = cx.root_mark();
                cx.root(v);
                let stack = if v.is_object() {
                    cx.get_named(v, "stack").ok().and_then(|s| s.as_str_id()).map(|s| cx.vm.str_of(s).to_string())
                } else { None };
                let name = if v.is_object() { cx.get_named(v, "name").ok().unwrap_or(JsValue::UNDEFINED) } else { JsValue::UNDEFINED };
                let name = name.as_str_id().map_or_else(|| "Error".into(), |s| cx.vm.str_of(s).to_string());
                let msg = cx.to_string(v).map(|s| s.to_string()).unwrap_or_else(|_| "Audio worklet threw an exception".into());
                cx.root_reset(mark);
                let message = if msg.starts_with(&name) { msg } else { format!("{name}: {msg}") };
                Ok((message, stack))
            }).unwrap_or_else(|_| ("Audio worklet threw an exception".into(), None)),
            _ => ("Audio worklet exceeded its execution budget".into(), None),
        };
        if self.stop.as_ref().is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire)) { return message; }
        let (filename, lineno) = stack.as_deref().and_then(top_frame).unwrap_or((source, 1));
        self.host.faults.push(ProcessorFault { instance, message: message.clone(), filename, lineno, colno: 1 });
        message
    }

    pub(super) fn process(&mut self, id: u64, frame: u64, inputs: &[&[&[f32]]], outputs: &mut [&mut [&mut [f32]]],
        params: &[(&str, &[f32])]) -> bool {
        // W3C: the microtask checkpoint follows the render quantum (every processor of it), so
        // the first process() call of a new quantum runs the last one's microtasks first.
        if self.host.delivery_frame != Some(frame) {
            if self.js.has_pending_microtasks() { let _ = self.js.run_microtasks(Some(&mut self.host)); }
            self.host.delivery_frame = Some(frame);
            if let Err(e) = deliver_messages(&mut self.js, &mut self.host) {
                for buf in outputs.iter_mut().flat_map(|bus| bus.iter_mut()) { buf.fill(0.0); }
                self.fail(id, e);
                return false;
            }
        }
        self.host.frame = frame;
        let result = self.js.with_context(Some(&mut self.host), |cx| {
            cx.with_temp_roots(|cx| {
                // An errored (or never constructed) processor renders silence.
                let Some(inst) = state(cx).processors.get_mut(&id) else { return Ok(None) };
                let object = inst.object;
                let mut q = inst.quantum.take();
                if !q.as_ref().is_some_and(|q| q.matches(cx.vm, inputs, outputs, params)) {
                    q = Some(Quantum::new(cx.vm, inputs, outputs, params)?);
                }
                let q = q.unwrap();
                for &v in &q.arguments { cx.root(v); }
                for (channels, bus) in inputs.iter().zip(&q.input) {
                    for (data, &view) in channels.iter().zip(bus) { crate::audio_param_js::write_typed(cx.vm, view, data, &[]); }
                }
                for &view in q.output.iter().flatten() { if let Some(bytes) = samples(cx.vm, view) { bytes.fill(0); } }
                for ((_, data), (_, view)) in params.iter().zip(&q.params) { crate::audio_param_js::write_typed(cx.vm, *view, data, &[]); }
                let method = cx.get_named(object, "process")?;
                let outcome = cx.call(method, object, &q.arguments)?;
                let active = cx.vm.truthy(outcome);
                for (channels, bus) in outputs.iter_mut().zip(&q.output) {
                    for (data, &view) in channels.iter_mut().zip(bus) {
                        if let Some(bytes) = cx.vm.as_bytes_view(view) {
                            for (v, b) in data.iter_mut().zip(bytes.chunks_exact(4)) { *v = f32::from_le_bytes(b.try_into().unwrap()); }
                        } else { data.fill(0.0); }
                    }
                }
                state(cx).processors.get_mut(&id).unwrap().quantum = Some(q);
                Ok(Some(active))
            })
        });
        match result {
            Ok(Some(active)) => active,
            Ok(None) => { for buf in outputs.iter_mut().flat_map(|bus| bus.iter_mut()) { buf.fill(0.0); } false }
            Err(e) => {
                // W3C: an exception from process() (or its lookup) errors the processor: silence
                // from this quantum on, and `processorerror` at the node.
                for buf in outputs.iter_mut().flat_map(|bus| bus.iter_mut()) { buf.fill(0.0); }
                self.fail(id, e);
                false
            }
        }
    }
}

fn processor_base(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.vm.native_new_target;
    if target.is_undefined() { return Err(cx.vm.type_error("AudioWorkletProcessor requires new")); }
    let port = state(cx).pending_port.take().ok_or_else(|| cx.vm.type_error("Illegal AudioWorkletProcessor construction"))?;
    cx.root(port);
    let proto = cx.prototype_for_new(target, cx.vm.realm.object_proto)?;
    let o = cx.vm.alloc_ordinary(Some(proto));
    let key = cx.vm.atoms.intern("port");
    cx.vm.define_value(o, key, port, PropFlags(PropFlags::ENUMERABLE));
    Ok(JsValue::from_obj(o))
}

fn register(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let name = cx.to_string(arg(args, 0))?.to_string();
    let ctor = arg(args, 1);
    // W3C registerProcessor(): the name, then the constructor and its prototype. `process` is
    // looked up on the instance at each render quantum, not here.
    if name.is_empty() || state(cx).constructors.contains_key(&name) {
        return Err(exception(cx, "NotSupportedError", "Processor name is empty or already registered"));
    }
    if !cx.vm.is_constructor(ctor) { return Err(cx.vm.type_error("The processor definition must be a constructor")); }
    let proto = cx.get_v(ctor, Atom::PROTOTYPE)?;
    if !proto.is_object() { return Err(cx.vm.type_error("The processor's prototype must be an object")); }
    let descriptors = cx.get_named(ctor, "parameterDescriptors")?;
    let mut params = Vec::new();
    if !descriptors.is_undefined() {
        let mut names = HashSet::new();
        cx.root(descriptors);
        for_each_iterable(cx, descriptors, |cx, d| {
            let v = cx.get_named(d, "name")?;
            if v.is_undefined() { return Err(cx.vm.type_error("Missing AudioParam name")); }
            let name = cx.to_string(v)?.to_string();
            if !names.insert(name.clone()) { return Err(exception(cx, "NotSupportedError", "Duplicate AudioParam name")); }
            let mut num = |key, fallback| -> JsResult<f32> {
                let v = cx.get_named(d, key)?;
                let n = if v.is_undefined() { fallback } else { cx.to_number(v)? as f32 };
                if n.is_finite() { Ok(n) } else { Err(cx.vm.type_error("AudioParam descriptor must be finite")) }
            };
            let default_value = num("defaultValue", 0.)?;
            let min_value = num("minValue", f32::MIN)?;
            let max_value = num("maxValue", f32::MAX)?;
            if !(min_value..=max_value).contains(&default_value) { return Err(exception(cx, "InvalidStateError", "AudioParam default is outside its range")); }
            let rate = cx.get_named(d, "automationRate")?;
            let automation_rate = if rate.is_undefined() { AutomationRate::ARate } else { match &*cx.to_string(rate)? {
                "a-rate" => AutomationRate::ARate, "k-rate" => AutomationRate::KRate, _ => return Err(cx.vm.type_error("Invalid automationRate")),
            }};
            params.push(WorkletParameter { name, default_value, min_value, max_value, automation_rate });
            Ok(())
        })?;
    }
    let h = state(cx);
    if h.constructors.contains_key(&name) { return Err(exception(cx, "NotSupportedError", "Processor already registered")); }
    h.constructors.insert(name.clone(), ctor);
    if h.loading { h.registrations.push((name, params)); }
    else { h.registry.lock().unwrap_or_else(|e| e.into_inner()).insert(name, params); }
    Ok(JsValue::UNDEFINED)
}

struct Quantum {
    arguments: [JsValue; 3],
    input: Vec<Vec<JsValue>>, output: Vec<Vec<JsValue>>, params: Vec<(String, JsValue)>,
}

fn samples(vm: &mut Vm, view: JsValue) -> Option<&mut Vec<u8>> {
    let (buffer, _, _) = crate::audio_param_js::f32_view(vm, view)?;
    vm.attached_buffer_vec_mut(buffer)
}
fn view(vm: &mut Vm, len: usize) -> JsResult<JsValue> {
    let bytes = len.saturating_mul(4);
    vm.check_alloc(bytes)?;
    let buffer = vm.new_array_buffer(vec![0; bytes]);
    let kind = TypedArrayKind::Float32;
    Ok(JsValue::from_obj(vm.alloc_typed_array(kind, buffer, 0, len)))
}
fn frozen(vm: &mut Vm, items: &[JsValue]) -> JsValue {
    let o = vm.new_array(Vec::new());
    for (i, &v) in items.iter().enumerate() { vm.define_value(o, Atom::from_index(i as u32).unwrap(), v, PropFlags(PropFlags::ENUMERABLE)); }
    vm.set_array_length_writable(o, false);
    vm.set_object_extensible(o, false);
    JsValue::from_obj(o)
}
fn buses<I: Iterator<Item=usize>>(vm: &mut Vm, sizes: impl Iterator<Item=I>) -> JsResult<(JsValue, Vec<Vec<JsValue>>)> {
    let mut outer = Vec::new();
    let mut views = Vec::new();
    for bus in sizes {
        let row: Vec<_> = bus.map(|len| view(vm, len)).collect::<JsResult<_>>()?;
        outer.push(frozen(vm, &row));
        views.push(row);
    }
    Ok((frozen(vm, &outer), views))
}
impl Quantum {
    fn new(vm: &mut Vm, inputs: &[&[&[f32]]], outputs: &[&mut [&mut [f32]]], params: &[(&str, &[f32])]) -> JsResult<Self> {
        let (i, input) = buses(vm, inputs.iter().map(|b| b.iter().map(|s| s.len())))?;
        let (o, output) = buses(vm, outputs.iter().map(|b| b.iter().map(|s| s.len())))?;
        let p = vm.alloc_ordinary(None);
        let mut values = Vec::with_capacity(params.len());
        for &(name, data) in params {
            let v = view(vm, data.len())?;
            let key = vm.atoms.intern(name);
            vm.define_value(p, key, v, PropFlags(PropFlags::ENUMERABLE));
            values.push((name.to_owned(), v));
        }
        vm.set_object_extensible(p, false);
        Ok(Self { arguments: [i, o, JsValue::from_obj(p)], input, output, params: values })
    }
    fn matches(&self, vm: &Vm, inputs: &[&[&[f32]]], outputs: &[&mut [&mut [f32]]], params: &[(&str, &[f32])]) -> bool {
        let len = |v| vm.as_bytes_view(v).map(|b| b.len() / 4);
        self.input.len() == inputs.len() && self.output.len() == outputs.len() && self.params.len() == params.len()
            && self.input.iter().zip(inputs).all(|(bus, src)| bus.iter().map(|&v| len(v)).eq(src.iter().map(|s| Some(s.len()))))
            && self.output.iter().zip(outputs).all(|(bus, dst)| bus.iter().map(|&v| len(v)).eq(dst.iter().map(|s| Some(s.len()))))
            && self.params.iter().zip(params).all(|((n,v), (key,data))| n == key && len(*v) == Some(data.len()))
    }
}

fn port_token(cx: &mut JsContext, v: JsValue) -> JsResult<u64> {
    let class = state(cx).port_class;
    crate::messaging_js::dyn_id(cx.vm, v, class).ok_or_else(|| cx.vm.type_error("Illegal MessagePort receiver"))
}
fn adopt(cx: &mut JsContext, id: PortId) -> (u64, JsValue) {
    let h = state(cx);
    h.next_port += 1;
    let (token, proto, class_id) = (h.next_port, h.port_proto, h.port_class);
    h.hub.set_enabled(id, false);
    h.hub.rebind_wake(id, h.wake.clone());
    let obj = cx.vm.alloc_host_object(Some(proto), class_id, token, vec![]);
    state(cx).ports.insert(token, (id, obj, false));
    (token, JsValue::from_obj(obj))
}
fn deliver_messages(js: &mut JsRuntime, host: &mut State) -> JsResult<()> {
    for _ in 0..MAX_PORT_TASKS_PER_TURN {
        if !js.with_context(Some(host), deliver_one)? { break; }
        if js.has_pending_microtasks() { js.run_microtasks(Some(host))?; }
    }
    Ok(())
}

fn deliver_one(cx: &mut JsContext) -> JsResult<bool> {
    let h = state(cx);
    let Some((port, env)) = h.ports.values().filter(|p| p.2)
        .find_map(|&(id, obj, _)| Some((JsValue::from_obj(obj), h.hub.pop_ready(id)?))) else { return Ok(false); };
    let dispatch = h.dispatch;
    let mark = cx.root_mark();
    cx.root(port);
    let event = cx.vm.new_object();
    cx.root(JsValue::from_obj(event));
    let ty = match decode(cx, env.payload) {
        Ok((data, ports)) => {
            field(cx.vm, event, "data", data);
            let arr = frozen(cx.vm, &ports);
            field(cx.vm, event, "ports", arr);
            "message"
        }
        Err(JsException::BudgetExceeded) => return Err(JsException::BudgetExceeded),
        Err(_) => "messageerror",
    };
    let name = cx.vm.new_string(ty);
    field(cx.vm, event, "type", name);
    field(cx.vm, event, "target", port);
    let dispatched = cx.call(dispatch, JsValue::UNDEFINED, &[port, JsValue::from_obj(event)]);
    cx.root_reset(mark);
    if matches!(dispatched, Err(JsException::BudgetExceeded)) { return Err(JsException::BudgetExceeded); }
    Ok(true)
}

fn clone_error(cx: &mut JsContext) -> JsException { exception(cx, "DataCloneError", "Value cannot be cloned into an audio worklet message") }
#[derive(Default)]
struct Encoder {
    memo: HashMap<ObjId, u32>, nodes: Vec<WireNode>, bytes: usize,
    buffers: Vec<ObjId>, ports: Vec<(ObjId, u64, PortId)>,
}
fn post_message(cx: &mut JsContext, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let token = port_token(cx, this)?;
    let mut w = Encoder::default();
    let transfers = transfer_arg(cx, arg(a, 1))?;
    if !transfers.is_empty() {
        let mut seen = HashSet::new();
        for v in transfers {
            let o = v.as_obj().ok_or_else(|| clone_error(cx))?;
            if seen.len() >= MAX_WIRE_NODES || !seen.insert(o) { return Err(clone_error(cx)); }
            if cx.vm.is_transferable_array_buffer(o) { w.buffers.push(o); }
            else {
                let t = port_token(cx, v).map_err(|_| clone_error(cx))?;
                let id = state(cx).ports.get(&t).filter(|_| t != token).map(|p| p.0).ok_or_else(|| clone_error(cx))?;
                w.ports.push((o, t, id));
            }
        }
    }
    let root = w.encode(cx, arg(a, 0), 0)?;
    if w.buffers.iter().any(|o| !cx.vm.is_transferable_array_buffer(*o)) || w.ports.iter().any(|(_,t,_)| !state(cx).ports.contains_key(t)) {
        return Err(clone_error(cx));
    }
    for o in w.buffers { cx.vm.detach_array_buffer(o); }
    let h = state(cx);
    let Some(&(id, _, _)) = h.ports.get(&token) else { return Ok(JsValue::UNDEFINED); };
    let ports: Vec<_> = w.ports.into_iter().map(|(_,t,pid)| { h.ports.remove(&t); pid }).collect();
    if !h.hub.post(id, PortEnvelope::new(WirePayload { root, nodes: w.nodes, ports: ports.clone(), stream_ports: 0 }, String::new())) {
        for pid in ports { h.hub.close(pid); }
        if h.hub.is_entangled(id) {
            return Err(exception(cx, "QuotaExceededError", "MessagePort queue is full"));
        }
    }
    Ok(JsValue::UNDEFINED)
}
impl Encoder {
    fn charge(&mut self, cx: &mut JsContext, n: usize) -> JsResult<()> {
        self.bytes = self.bytes.saturating_add(n);
        if self.bytes > MAX_WIRE_BYTES { Err(clone_error(cx)) } else { Ok(()) }
    }
    fn encode(&mut self, cx: &mut JsContext, v: JsValue, depth: usize) -> JsResult<WireValue> {
        cx.vm.tick()?;
        use WireValue as V;
        if v.is_undefined() { return Ok(V::Undefined); }
        if v.is_null() { return Ok(V::Null); }
        if let Some(b) = v.as_bool() { return Ok(V::Bool(b)); }
        if let Some(n) = v.as_int() { return Ok(V::Int(n)); }
        if let Some(n) = v.as_number() { return Ok(V::Float(n)); }
        if let Some(s) = v.as_str_id() {
            if cx.vm.heap.is_ill_formed(s) {
                let units = cx.vm.str_to_utf16(s).into_owned();
                self.charge(cx, units.len() * 2)?;
                return Ok(V::Utf16(units));
            }
            let len = cx.vm.str_of(s).len();
            self.charge(cx, len)?;
            return Ok(V::Str(cx.vm.str_of(s).to_owned()));
        }
        if let Some(b) = v.as_bigint() {
            let n = cx.vm.heap.bigint(b);
            let neg = n.is_negative();
            let mag_le = n.magnitude_le();
            self.charge(cx, mag_le.len())?;
            return Ok(V::BigInt { neg, mag_le });
        }
        let o = v.as_obj().ok_or_else(|| clone_error(cx))?;
        if o == cx.vm.global || cx.vm.shared_block(o).is_some() { return Err(clone_error(cx)); }
        if let Some(&i) = self.memo.get(&o) { return Ok(V::NodeRef(i)); }
        if depth > MAX_WIRE_DEPTH || self.nodes.len() >= MAX_WIRE_NODES { return Err(clone_error(cx)); }
        cx.root(v);
        let i = self.nodes.len() as u32;
        self.memo.insert(o, i);
        self.nodes.push(WireNode::Date(0.));
        let next = depth + 1;
        use WireNode as N;
        let n = match cx.vm.object_class(o) {
            ObjectClass::Ordinary | ObjectClass::Array => {
                let array = cx.vm.array_len(o);
                let (mut entries, mut props) = (Vec::new(), Vec::new());
                let keys = cx.vm.own_keys(o);
                cx.root_atoms(&keys);
                for k in keys {
                    if cx.vm.atoms.is_symbol(k) || cx.vm.atoms.is_private(k) || !cx.vm.own_flags(o,k).is_some_and(|f| f.enumerable()) { continue; }
                    let val = cx.get_v(v,k)?;
                    let val = self.encode(cx,val,next)?;
                    if let Some(k) = array.and(cx.vm.atoms.array_index(k)) { entries.push((k,val)); }
                    else { props.push((cx.vm.atoms.to_rc(k).to_string(), val)); }
                }
                if let Some(len) = array { N::Array { len, entries, props } } else { N::PlainObject(props) }
            }
            ObjectClass::ArrayBuffer => {
                let Some(bytes) = cx.vm.array_buffer_bytes(o) else { return Err(clone_error(cx)) };
                let len = bytes.len();
                self.charge(cx, len)?;
                let bytes = cx.vm.array_buffer_bytes(o).unwrap().to_vec();
                match cx.vm.array_buffer_max_byte_length(o) {
                    Some(max_byte_length) => N::ResizableArrayBuffer { bytes, max_byte_length },
                    None => N::ArrayBuffer(bytes),
                }
            }
            ObjectClass::TypedArray | ObjectClass::DataView if !cx.vm.view_range_valid(o) => return Err(clone_error(cx)),
            ObjectClass::TypedArray => {
                let view = cx.vm.typed_array_info(o).unwrap();
                let V::NodeRef(buffer_node) = self.encode(cx, JsValue::from_obj(view.buffer), next)? else { unreachable!() };
                if cx.vm.view_tracks_length(view.buffer, o) {
                    N::TrackingView { kind: Some(view.kind as u8), buffer_node, byte_offset: view.byte_offset }
                } else { N::TypedArray { kind: view.kind as u8, buffer_node, byte_offset: view.byte_offset, len: view.len } }
            }
            ObjectClass::DataView => {
                let view = cx.vm.data_view_info(o).unwrap();
                let V::NodeRef(buffer_node) = self.encode(cx, JsValue::from_obj(view.buffer), next)? else { unreachable!() };
                if cx.vm.view_tracks_length(view.buffer, o) {
                    N::TrackingView { kind: None, buffer_node, byte_offset: view.byte_offset }
                } else { N::DataView { buffer_node, byte_offset: view.byte_offset, byte_len: view.byte_len } }
            }
            ObjectClass::Date => N::Date(cx.vm.date_value(o).unwrap()),
            ObjectClass::RegExp => {
                let re = cx.vm.regexp_compiled(o).unwrap();
                N::RegExp { pattern:re.pattern.to_string(), flags:re.flags_str.to_string() }
            }
            ObjectClass::BoxedPrimitive => {
                let p = cx.vm.boxed_primitive(o).unwrap();
                self.encode(cx, p, depth)?.boxed().ok_or_else(|| clone_error(cx))?
            }
            ObjectClass::Error if is_dom_exception(cx, o) => {
                let name = cx.get_named(v,"name")?; let name = cx.to_string(name)?.to_string();
                let msg = cx.get_named(v,"message")?; let message = cx.to_string(msg)?.to_string();
                N::DomException { name, message }
            }
            ObjectClass::Error => {
                let name = cx.get_named(v,"name")?; let name = cx.to_string(name)?.to_string();
                let msg = cx.get_named(v,"message")?; let message = cx.to_string(msg)?.to_string();
                let cause = if cx.vm.own_flags(o,Atom::CAUSE).is_some() { let c = cx.get_v(v,Atom::CAUSE)?; Some(Box::new(self.encode(cx,c,next)?)) } else { None };
                N::Error { kind:name.clone(),name,message,cause }
            }
            class @ (ObjectClass::Map | ObjectClass::Set) => {
                let pairs: Vec<_> = cx.vm.collection_entries(o).unwrap().iter().flatten().copied().collect();
                for &(k,v) in &pairs { cx.root(k); cx.root(v); }
                if class == ObjectClass::Set {
                    N::Set(pairs.into_iter().map(|(k,_)| self.encode(cx,k,next)).collect::<JsResult<_>>()?)
                } else { N::Map(pairs.into_iter().map(|(k,v)| Ok((self.encode(cx,k,next)?, self.encode(cx,v,next)?))).collect::<JsResult<_>>()?) }
            }
            ObjectClass::Host => N::Port(self.ports.iter().position(|p| p.0 == o).ok_or_else(|| clone_error(cx))?),
            _ => return Err(clone_error(cx)),
        };
        self.nodes[i as usize] = n;
        Ok(V::NodeRef(i))
    }
}

fn decode(cx: &mut JsContext, payload: WirePayload) -> JsResult<(JsValue, Vec<JsValue>)> {
    use WireNode as N;
    use TypedArrayKind::*;
    let WirePayload { root, mut nodes, ports, .. } = payload;
    let ports: Vec<_> = ports.into_iter().map(|id| { let (_,v) = adopt(cx,id); cx.root(v) }).collect();
    cx.vm.check_alloc(nodes.len().saturating_mul(64))?;
    let mut objects = vec![JsValue::UNDEFINED; nodes.len()];
    let types = [Int8, Uint8, Uint8Clamped, Int16, Uint16, Int32, Uint32, Float32, Float64, BigInt64, BigUint64, Float16];
    for pass in [false, true] {
        for (i,n) in nodes.iter_mut().enumerate() {
            if matches!(n,N::TypedArray { .. } | N::DataView { .. } | N::TrackingView { .. }) != pass { continue; }
            cx.vm.tick()?;
            let r = &cx.vm.realm;
            let obj = match n {
                N::PlainObject(_) => cx.vm.alloc_ordinary(Some(r.object_proto)),
                N::Array { len,.. } => cx.vm.new_array_with_len(*len),
                N::Date(ms) => cx.vm.alloc_date(*ms),
                N::BoxedNumber(x) => cx.vm.alloc_boxed_primitive(Some(r.number_proto), JsValue::number(*x)),
                N::BoxedBool(x) => cx.vm.alloc_boxed_primitive(Some(r.boolean_proto), JsValue::from_bool(*x)),
                N::BoxedString(s) => {
                    let proto = r.string_proto;
                    let value = cx.vm.new_string(s);
                    cx.vm.alloc_boxed_primitive(Some(proto), value)
                }
                N::BoxedUtf16(units) => {
                    let value = cx.vm.new_string_utf16(units);
                    cx.vm.alloc_boxed_primitive(Some(cx.vm.realm.string_proto), value)
                }
                N::BoxedBigInt { neg, mag_le } => {
                    let big = makepad_js::bigint::JsBigInt::from_magnitude_le(*neg, mag_le);
                    let value = cx.vm.new_bigint(big)?;
                    cx.vm.alloc_boxed_primitive(Some(cx.vm.realm.bigint_proto), value)
                }
                N::Map(_) => cx.vm.alloc_map(Some(r.collection_protos[0])),
                N::Set(_) => cx.vm.alloc_set(Some(r.collection_protos[1])),
                N::TrackingView { kind,buffer_node,byte_offset } => {
                    let buffer = objects.get(*buffer_node as usize).and_then(|v| v.as_obj()).ok_or_else(|| clone_error(cx))?;
                    let kind = kind.map(|k| types.get(k as usize).copied().ok_or_else(|| clone_error(cx))).transpose()?;
                    cx.vm.try_alloc_tracking_view(kind, buffer, *byte_offset).ok_or_else(|| clone_error(cx))?
                }
                N::TypedArray { kind,buffer_node,byte_offset,len } => {
                    let kind = *types.get(*kind as usize).ok_or_else(|| clone_error(cx))?;
                    let buffer = objects.get(*buffer_node as usize).and_then(|v| v.as_obj()).ok_or_else(|| clone_error(cx))?;
                    cx.vm.try_alloc_typed_array(kind, buffer, *byte_offset, *len).ok_or_else(|| clone_error(cx))?
                }
                N::DataView { buffer_node,byte_offset,byte_len } => {
                    let buffer = objects.get(*buffer_node as usize).and_then(|v| v.as_obj()).ok_or_else(|| clone_error(cx))?;
                    cx.vm.try_alloc_data_view(buffer, *byte_offset, *byte_len).ok_or_else(|| clone_error(cx))?
                }
                N::ArrayBuffer(data) | N::ResizableArrayBuffer { bytes: data, .. } => {
                    cx.vm.check_alloc(data.len())?;
                    let buffer = cx.vm.new_array_buffer(std::mem::take(data));
                    if let N::ResizableArrayBuffer { max_byte_length, .. } = n {
                        if !cx.vm.make_array_buffer_resizable(buffer, *max_byte_length) { return Err(clone_error(cx)); }
                    }
                    buffer
                }
                N::DomException { name, message } => {
                    let v = new_exception(cx,name,message)?;
                    objects[i] = cx.root(v); continue;
                }
                N::Error { name, message,.. } => {
                    let proto = r.error_protos[0];
                    let v = cx.vm.new_error_with_proto(proto, name, message);
                    let name = cx.vm.new_string(name);
                    cx.vm.define_value(v, Atom::NAME, name, PropFlags::HIDDEN);
                    objects[i] = cx.root(JsValue::from_obj(v)); continue;
                }
                N::RegExp { pattern, flags } => {
                    let ctor = JsValue::from_obj(cx.vm.realm.regexp_ctor);
                    let args = [cx.vm.new_string(pattern),cx.vm.new_string(flags)];
                    let v = cx.construct(ctor,&args,ctor)?;
                    objects[i] = cx.root(v); continue;
                }
                N::Port(idx) => { objects[i] = *ports.get(*idx).ok_or_else(|| clone_error(cx))?; continue; }
                // Geometry interfaces and CryptoKey are not exposed to AudioWorkletGlobalScope.
                N::FileList(_) | N::Blob { .. } | N::ImageBitmap { .. } | N::Geometry { .. } | N::CryptoKey(_) | N::Stream { .. } | N::VideoFrame { .. } | N::OffscreenCanvas { .. } | N::MediaSourceHandle(_) | N::WasmModule(_) | N::ImageData { .. } => return Err(clone_error(cx)),
            };
            objects[i] = cx.root(JsValue::from_obj(obj));
        }
    }
    for (n,&obj) in nodes.iter().zip(&objects) {
        let o = obj.as_obj().unwrap();
        let value = |cx: &mut JsContext,v| decode_value(cx,v,&objects);
        match n {
            N::PlainObject(props) | N::Array { props,.. } => {
                if let N::Array { entries,.. } = n { for (idx,v) in entries {
                    let v = value(cx,v)?; let k = cx.index_key(*idx as usize); cx.vm.define_value(o,k,v,PropFlags::DEFAULT);
                }}
                for (k,v) in props { let v = value(cx,v)?; field(cx.vm,o,k,v); }
            }
            N::Map(pairs) => for (k,v) in pairs {
                let set = state(cx).map_set;
                let args = [value(cx,k)?,value(cx,v)?]; cx.call(set,obj,&args)?;
            }
            N::Set(items) => for v in items {
                let add = state(cx).set_add; let v = value(cx,v)?; cx.call(add,obj,&[v])?;
            }
            N::Error { cause:Some(v),.. } => { let v = value(cx,v)?; cx.vm.define_value(o,Atom::CAUSE,v,PropFlags::HIDDEN); }
            _ => {}
        }
    }
    Ok((decode_value(cx,&root,&objects)?,ports))
}
fn decode_value(cx: &mut JsContext, v: &WireValue, objects: &[JsValue]) -> JsResult<JsValue> {
    use WireValue as V;
    cx.vm.tick()?;
    Ok(match v {
        V::Undefined => JsValue::UNDEFINED, V::Null => JsValue::NULL, V::Bool(b) => JsValue::from_bool(*b),
        V::Int(n) => JsValue::from_i32(*n), V::Float(n) => JsValue::number(*n), V::Str(s) => cx.vm.new_string(s),
        V::Utf16(units) => cx.vm.new_string_utf16(units),
        V::NodeRef(i) => *objects.get(*i as usize).ok_or_else(|| clone_error(cx))?,
        V::BigInt { neg,mag_le } => {
            use makepad_js::bigint::JsBigInt;
            cx.vm.new_bigint(JsBigInt::from_magnitude_le(*neg, mag_le))?
        }
    })
}

pub(super) fn module_requests(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    use makepad_js::{atom::AtomTable, parser::parse_module, ErrorKind};
    use crate::js_host::with_host;
    use makepad_web_net::Url;
    let source = cx.to_string(arg(args, 0))?;
    let url = cx.to_string(arg(args, 1))?;
    let mime = cx.to_string(arg(args, 2))?;
    let base = Url::parse(&url).map_err(|e| cx.vm.type_error(&e.to_string()))?;
    let check = |cx: &mut JsContext, url: &Url| with_host(cx, |vm, h| { let doc = h.script_doc(); h.check_worklet_module(vm, doc, url) });
    check(cx, &base)?;
    if !crate::modules_js::is_js_mime(Some(&mime), base.scheme()) {
        return with_host(cx, |vm, h| Err(h.dom_exception(vm, "AbortError", "Worklet module requires a JavaScript MIME type")));
    }
    let parsed = parse_module(&source, &mut AtomTable::new())
        .map_err(|e| cx.vm.throw_error(ErrorKind::SyntaxError, &format!("{} ({}:{})", e.message, url, e.line)))?;
    let map = crate::import_map::ImportMap::default();
    let mut urls = Vec::with_capacity(parsed.requests.len());
    for (request, attributes) in parsed.requests.iter().zip(&parsed.request_attributes) {
        if !attributes.is_empty() { return Err(cx.vm.type_error("Unsupported worklet module import attributes")); }
        let resolved = map.resolve(request, &base, None).map_err(|msg| cx.vm.type_error(&msg))?;
        check(cx, &resolved)?;
        let url = cx.vm.new_string(&resolved.to_string());
        urls.push(cx.root(url));
    }
    Ok(JsValue::from_obj(cx.vm.new_array(urls)))
}
