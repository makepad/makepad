//! `AudioWorklet` / `AudioWorkletNode` on the page side: the worklet scope owner, module
//! submission and node construction.

use super::*;
use crate::messaging_js::PortHub;
use crate::structured_wire::{PortId, WirePayload};
use makepad_web_audio::worklet_thread::{OfflineWorklet, WorkletThread};
use makepad_web_audio::WorkletProcessorBridge;

enum WorkletOwner { Offline(OfflineWorklet<worklet::Realm>), Live(WorkletThread<Result<worklet::Realm, String>>) }
struct WorkletScope {
    owner: WorkletOwner,
    hub: Arc<PortHub>,
    /// The page side of `AudioWorklet.port` until script first reads it.
    shared: Option<PortId>,
    registry: worklet::Registry,
}
impl Drop for WorkletScope {
    fn drop(&mut self) { if let Some(page) = self.shared.take() { self.hub.close(page); } }
}
fn worklet_scope<'a>(c: &'a mut Ctx, hub: Arc<PortHub>, fuel: u64, faults: worklet::FaultSink, cross_origin_isolated: bool)
    -> Result<&'a mut WorkletScope, String> {
    let (rate, quantum, closed) = (c.sample_rate, c.quantum, c.closed());
    let (capacity, slot) = match &mut c.engine {
        Engine::Live { io: Some(io), .. } => (Some(io.control.limits().max_commands_per_quantum), &mut io.control.worklet_scope),
        Engine::Live { io: None, .. } => return Err("Audio context is closed".into()),
        Engine::Offline { eng, .. } => (None, &mut eng.worklet_scope),
    };
    // A closed context keeps the scope it has (a finished offline realm still answers) but
    // starts no new one.
    if slot.is_none() && closed { return Err("Audio context is closed".into()); }
    if slot.is_none() {
        let host = hub.clone();
        let (page, global) = hub.create_entangled_pair(faults.wake.clone(), None);
        let registry = worklet::Registry::default();
        let realm_registry = registry.clone();
        let owner = if let Some(capacity) = capacity {
            WorkletOwner::Live(WorkletThread::spawn(capacity,
                move |stop| {
                    // Its ports wake this thread: they deliver between quanta, or while idle.
                    let me = std::thread::current();
                    let wake: crate::WakeFn = Arc::new(move || me.unpark());
                    worklet::Realm::new(rate, quantum, host, fuel, faults, Some(wake), global, realm_registry, cross_origin_isolated)
                        .map(|mut r| { r.set_abort(stop); r })
                },
                // `false` only clears the active source flag: the processor stays until its node goes.
                |realm, id, pipe| pipe.drain(|frame, inputs, outputs, params| {
                    let Ok(r) = realm else { return false };
                    r.process(id, frame, inputs, outputs, params)
                }),
                |realm, id| if let Ok(r) = realm { r.remove(id); },
                |realm| if let Ok(r) = realm { r.tick(None); },
            ).map_err(|e| { hub.close(page); hub.close(global); e.to_string() })?)
        } else {
            // The page's turn pumps an offline realm (`pump_offline`), so its ports wake the page.
            let wake = faults.wake.clone();
            let realm = worklet::Realm::new(rate, quantum, host, fuel, faults, wake, global, realm_registry, cross_origin_isolated)
                .inspect_err(|_| { hub.close(page); hub.close(global); })?;
            WorkletOwner::Offline(OfflineWorklet::new(realm))
        };
        *slot = Some(Box::new(WorkletScope { owner, hub, shared: Some(page), registry }));
    }
    slot.as_deref_mut().and_then(|s| s.downcast_mut()).ok_or_else(|| "Invalid worklet scope".into())
}

/// An offline context's realm takes its port messages in the page's turn.
pub(crate) fn pump_offline(c: &mut Ctx) {
    let Engine::Offline { eng, .. } = &mut c.engine else { return };
    let frame = eng.current_frame();
    let Some(scope) = eng.worklet_scope.as_deref_mut().and_then(|s| s.downcast_mut::<WorkletScope>()) else { return };
    if let WorkletOwner::Offline(realm) = &scope.owner { realm.with(|r| r.tick(Some(frame))); }
}

/// The context's current frame: what `currentFrame` reads in its worklet scope between quanta.
fn context_frame(c: &Ctx) -> u64 {
    match &c.engine {
        Engine::Offline { eng, .. } => eng.current_frame(),
        Engine::Live { ctrl, .. } => (ctrl.current_time() * f64::from(c.sample_rate)).round() as u64,
    }
}

type ModuleResult = Result<(), (String, String)>;
/// W3C processor construction data: the processor, its options and port, and the context frame
/// it is constructed at (its `currentFrame`).
struct Construction { id: u64, name: String, opts: WirePayload, port: PortId, frame: u64 }
struct WorkletCompletion<F: FnOnce(ModuleResult)>(Option<F>);
impl<F: FnOnce(ModuleResult)> WorkletCompletion<F> {
    fn finish(mut self, result: ModuleResult) { (self.0.take().unwrap())(result); }
}
impl<F: FnOnce(ModuleResult)> Drop for WorkletCompletion<F> {
    fn drop(&mut self) {
        if let Some(done) = self.0.take() { done(Err(("AbortError".into(), "Audio worklet closed".into()))); }
    }
}
// A queued construction owns its peer until the realm has successfully adopted it.
struct PendingWorkletPort(Arc<PortHub>, Option<PortId>);
impl PendingWorkletPort {
    fn adopted(&mut self) { self.1 = None; }
    fn completion(hub: Arc<PortHub>, wake: Option<crate::WakeFn>) -> (PortId, Self) {
        let (page, worker) = hub.create_entangled_pair(wake, None);
        (page, Self(hub, Some(worker)))
    }
    fn reply(self, result: ModuleResult) {
        let text = result.err().map(|(name, message)| format!("{name}\n{message}")).unwrap_or_default();
        let payload = WirePayload { root: crate::structured_wire::WireValue::Str(text), nodes: Vec::new(), ports: Vec::new(), stream_ports: 0 };
        if let Some(port) = self.1 { self.0.post(port, crate::messaging_js::PortEnvelope::new(payload, String::new())); }
    }
}
impl Drop for PendingWorkletPort {
    fn drop(&mut self) { if let Some(id) = self.1 { self.0.close(id); } }
}
impl WorkletScope {
    fn load(&mut self, source: String, url: String, deps: HashMap<String, (String, String)>,
        done: impl FnOnce(ModuleResult) + Send + 'static) {
        let completion = WorkletCompletion(Some(done));
        let registry = self.registry.clone();
        let load = move |realm: Result<&mut worklet::Realm, String>| {
            let result = realm.map_err(|e| ("AbortError".to_owned(), e)).and_then(|r| {
                let defs = r.load_graph(&source, &url, |req| deps.get(req).cloned().ok_or_else(|| format!("Missing module {req}")))?;
                registry.lock().unwrap_or_else(|e| e.into_inner()).extend(defs);
                Ok(())
            });
            completion.finish(result);
        };
        match &self.owner {
            WorkletOwner::Offline(id) => { id.with(|r| load(Ok(r))); }
            WorkletOwner::Live(worker) => { worker.submit(move |r, _| load(r.as_mut().map_err(|e| e.clone()))); }
        }
    }
    fn processor(&mut self, c: Construction, inputs: usize, channels: &[usize], params: Vec<String>, quantum: usize)
        -> Result<Box<dyn WorkletProcessorBridge>, String> {
        let Construction { id, name, opts, port, frame } = c;
        let mut pending = PendingWorkletPort(self.hub.clone(), Some(port));
        let create = move |r: &mut worklet::Realm| -> Result<(), String> {
            r.create(id, &name, opts, port, frame)?;
            pending.adopted();
            Ok(())
        };
        match &self.owner {
            WorkletOwner::Offline(realm) => {
                // A constructor that throws errors the processor (`processorerror`), not the node.
                let _ = realm.with(create).ok_or("Audio worklet closed")?;
                Ok(realm.processor(id, worklet::Realm::process, worklet::Realm::remove))
            }
            WorkletOwner::Live(worker) => {
                let (bridge, endpoint) = makepad_web_audio::worklet_pipeline::pipeline(inputs, channels, params, worker.thread(), quantum);
                if !worker.submit(move |r, nodes| {
                    if let Ok(r) = r {
                        if !endpoint.closed() && create(r).is_ok() { nodes.push((id, endpoint)); }
                    }
                }) { return Err("Audio worklet closed".into()); }
                Ok(bridge)
            }
        }
    }
}

pub(super) fn install_worklet(vm: &mut Vm, h: &mut WebHost) {
    if h.try_bootstrap_root_proto("Worklet").is_none() { define_interface(vm, h, "Worklet", "", illegal); }
    let proto = define_interface(vm, h, "AudioWorklet", "Worklet", illegal);
    method(vm, proto, "contextBase", 1, |cx, _, a| with_ctx(cx, arg(a, 0), |vm, h, id| {
        let doc = h.sub.audio.ctxs[&id].doc; // A frame's worklet modules resolve against the frame.
        Ok(vm.new_string(&h.document_base(doc).to_string()))
    }));
    method(vm, proto, "moduleRequests", 3, worklet::module_requests);
    // `AudioWorklet.port`: entangled with the global scope's `port`, there before `addModule()`.
    method(vm, proto, "sharedPort", 1, |cx, _, a| with_ctx(cx, arg(a, 0), |vm, h, id| {
        let Some(hub) = h.config.port_hub.clone() else { return Ok(JsValue::NULL) };
        let faults = worklet::FaultSink { list: h.sub.audio.faults.clone(), wake: h.config.wake.clone() };
        let fuel = h.config.worklet_ops_budget;
        let isolated = h.page.cross_origin_isolated();
        let c = h.sub.audio.ctxs.get_mut(&id).unwrap();
        let Ok(scope) = worklet_scope(c, hub, fuel, faults, isolated) else { return Ok(JsValue::NULL) };
        match scope.shared.take() { Some(page) => Ok(completion_port(vm, h, page)), None => Ok(JsValue::NULL) }
    }));
    method(vm, proto, "submitModule", 3, submit_module);
    method(vm, proto, "armClose", 1, |cx, _, args| with_ctx(cx, arg(args, 0), |vm, h, id| {
        let Engine::Live { io: Some(io), .. } = &mut h.sub.audio.ctxs.get_mut(&id).unwrap().engine else { return Ok(JsValue::UNDEFINED) };
        let Some(scope) = io.control.worklet_scope.as_deref_mut().and_then(|s| s.downcast_mut::<WorkletScope>()) else { return Ok(JsValue::UNDEFINED) };
        let WorkletOwner::Live(worker) = &mut scope.owner else { return Ok(JsValue::UNDEFINED) };
        let (page, reply) = PendingWorkletPort::completion(scope.hub.clone(), h.sub.wiz.msg.wake.clone());
        worker.on_joined(move || reply.reply(Ok(())));
        Ok(completion_port(vm, h, page))
    }));
    define_interface(vm, h, "AudioParamMap", "", illegal);
    let node = define_interface(vm, h, "AudioWorkletNode", "AudioNode", worklet_node);
    crate::audio_host::slot_attributes!(vm, node, "port");
    event_handlers!(vm, node; "processorerror");
    method(vm, node, "paramMap", 0, |cx, t, _| with_host(cx, |vm, h| {
        let obj = t.as_obj().ok_or_else(|| vm.type_error("Illegal invocation"))?;
        let map = crate::audio_host::extra(vm, obj);
        if crate::audio_host::node_id(vm, h, t).is_none() || !map.as_obj().is_some_and(|o| vm.object_class(o) == ObjectClass::Map) {
            return Err(vm.type_error("Illegal invocation"));
        }
        Ok(map)
    }));
}

/// What the bindings take from the realm. As parameters the page's own `let` and `class` of the
/// same name do not reach them, whenever they are installed.
const BINDINGS_USE: [&str; 13] = ["AudioWorklet", "AudioContext", "BaseAudioContext", "AudioWorkletNode", "AudioParamMap",
    "Worklet", "Object", "Function", "WeakMap", "Map", "Symbol", "fetch", "URL"];

/// The bindings wrap `AudioContext.close()` to wait for a live worklet; a frame's realm, which
/// has no `audioWorklet`, takes the native.
pub(super) fn install_bindings(cx: &mut JsContext) -> JsResult<()> {
    let close = |vm: &mut Vm, h: &WebHost| own(vm, h.bootstrap_root_proto("AudioContext"), "close").as_obj();
    let native = with_host(cx, |vm, h| Ok(close(vm, h)))?;
    let source = format!("(function({}) {{{}}})", BINDINGS_USE.join(","), include_str!("../../../audio/src/worklet_bindings.js"));
    cx.with_temp_roots(|cx| {
        let bindings = JsValue::from_obj(crate::cache_js::compile_function(cx, &source, "AudioWorklet")?);
        cx.root(bindings);
        let global = cx.vm.global;
        let used = BINDINGS_USE.map(|name| own(cx.vm, global, name));
        cx.call(bindings, JsValue::UNDEFINED, &used)
    })?;
    with_host(cx, |vm, h| {
        if let (Some(wrapper), Some(native)) = (close(vm, h), native) { h.frames.wrapped_natives.insert(wrapper, native); }
        Ok(())
    })
}

fn worklet_node(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    use crate::audio_param_js::ParamDesc;
    use makepad_web_audio::{AutomationRate, NodeSpec, ParamIndex, MAX_CHANNELS};
    let proto = new_proto(cx, "AudioWorkletNode")?;
    let ctx = this_ctx(cx, arg(a, 0))?;
    let name = cx.to_string(arg(a, 1))?.to_string();
    let supplied = arg(a, 2);
    if !supplied.is_nullish() && !supplied.is_object() { return Err(cx.vm.type_error("Expected AudioWorkletNodeOptions")); }
    let dict = cx.vm.new_object();
    let opts = cx.root(JsValue::from_obj(dict));
    for key in ["channelCount", "channelCountMode", "channelInterpretation", "numberOfInputs",
        "numberOfOutputs", "outputChannelCount", "processorOptions", "parameterData"] {
        let v = if supplied.is_object() { cx.get_named(supplied, key)? } else { JsValue::UNDEFINED };
        if !v.is_undefined() { field(cx.vm, dict, key, v); }
    }
    // The copy holds plain values: the enum members convert without calling getters twice.
    crate::audio_nodes_js::check_dict(cx, opts, Kind::Analyser)?;
    let get = |cx: &mut JsContext, k| -> JsResult<_> { Ok(own(cx.vm, dict, k)) };
    let count = |cx: &mut JsContext, k| -> JsResult<usize> {
        let v = get(cx, k)?;
        let n = if v.is_undefined() { 1 } else { cx.to_uint32(v)? };
        if n > u8::MAX as u32 {
            return with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotSupportedError", "Audio port count out of range")));
        }
        Ok(n as usize)
    };
    let inputs = count(cx, "numberOfInputs")?;
    let outputs = count(cx, "numberOfOutputs")?;
    let layout = get(cx, "outputChannelCount")?;
    let mut channels = Vec::new();
    if layout.is_undefined() {
        channels.resize(outputs, if inputs == 1 && outputs == 1 { 0 } else { 1 });
    } else {
        crate::web_apis::for_each_iterable(cx, layout, |cx, item| {
            let count = cx.to_uint32(item)? as usize;
            if !(1..=MAX_CHANNELS).contains(&count) {
                return with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotSupportedError", "Invalid output channel count")));
            }
            channels.push(count);
            Ok(())
        })?;
    }
    if channels.len() != outputs || inputs + outputs == 0 {
        return with_host(cx, |vm,h| Err(h.dom_exception(vm, "IndexSizeError", "Invalid worklet port configuration")));
    }
    field(cx.vm, dict, "numberOfInputs", JsValue::number(inputs as f64));
    field(cx.vm, dict, "numberOfOutputs", JsValue::number(outputs as f64));
    if !layout.is_undefined() {
        let counts = cx.vm.new_array(channels.iter().map(|&n| JsValue::number(n as f64)).collect());
        field(cx.vm, dict, "outputChannelCount", JsValue::from_obj(counts));
    }
    let wire = crate::structured_wire::serialize_with_transfer(cx, opts, JsValue::UNDEFINED, None)?;
    let (obj, map, descriptors, node_id) = with_host(cx, |vm,h| {
        let hub = h.config.port_hub.clone().expect("messaging installed");
        let wake = h.config.wake.clone();
        let fuel = h.config.worklet_ops_budget;
        let instance = h.fresh_id();
        let faults = worklet::FaultSink { list: audio(h).faults.clone(), wake: wake.clone() };
        let isolated = h.page.cross_origin_isolated();
        let c = audio(h).ctxs.get_mut(&ctx).unwrap();
        // A finished offline context still takes nodes (its realm keeps answering on their
        // ports); a closed live context has stopped its render thread.
        if c.closed() && !c.is_offline() { return Err(h.dom_exception(vm, "InvalidStateError", "AudioContext is closed")); }
        let (frame, quantum) = (context_frame(c), c.quantum);
        let scope = worklet_scope(c, hub.clone(), fuel, faults, isolated).map_err(|e| vm.type_error(&e))?;
        let descriptors = scope.registry.lock().unwrap_or_else(|e| e.into_inner()).get(&name).cloned();
        let Some(descriptors) = descriptors else { return Err(h.dom_exception(vm, "InvalidStateError", "Unknown processor")); };
        let (page_port, render_port) = hub.create_entangled_pair(wake, None);
        let names = descriptors.iter().map(|p| p.name.clone()).collect();
        let construction = Construction { id: instance, name, opts: wire, port: render_port, frame };
        let result = scope.processor(construction, inputs, &channels, names, quantum);
        let processor = result.map_err(|e| { hub.close(page_port); hub.close(render_port); vm.type_error(&e) })?;
        let spec = NodeSpec::Worklet { number_of_inputs: inputs, output_channels: channels, parameters: descriptors.clone(), processor };
        let node_id = c.create_node(spec).map_err(|e| { hub.close(page_port); hub.close(render_port); audio_err(vm,h,e) })?;
        // Analyser selects the ordinary AudioNode channel layout and zero built-in parameters.
        // The graph uses the worklet kind, and the wrapper has the AudioWorkletNode prototype.
        let obj = wrap_node(vm,h,ctx,Kind::Analyser,node_id,proto,(inputs,outputs),0.,Mirror::default());
        let a = audio(h);
        let tid = a.ctxs[&ctx].nodes[&node_id];
        a.nodes.get_mut(&tid).unwrap().worklet_instance = Some(instance);
        a.worklet_nodes.insert(instance, (ctx, node_id));
        vm.temp_roots.push(JsValue::from_obj(obj));
        let port = crate::messaging_js::adopt_port(vm, h, page_port);
        crate::messaging_js::take_ports(h, &[page_port]);
        crate::audio_host::set_slot(vm, h, obj, "port", port);
        let map = vm.alloc_map(Some(vm.realm.collection_protos[0]));
        set_extra(vm, obj, JsValue::from_obj(map));
        vm.temp_roots.pop();
        Ok((obj, JsValue::from_obj(map), descriptors, node_id))
    })?;
    let node = cx.root(JsValue::from_obj(obj));
    let data = get(cx, "parameterData")?;
    cx.root(data);
    for (i,d) in descriptors.into_iter().enumerate() {
        let k = cx.vm.new_string(&d.name);
        cx.root(k);
        let (param, set) = with_host(cx, |vm,h| {
            let param = new_param(vm,h,ctx,ParamTarget::Node(node_id,ParamIndex(i as u8)),ParamDesc {
                name: "", default: d.default_value, min: d.min_value, max: d.max_value,
                k_rate: d.automation_rate == AutomationRate::KRate, fixed: false,
            });
            Ok((param, h.intrinsics.unwrap().map_set))
        })?;
        cx.root(param);
        cx.call(JsValue::from_obj(set), map, &[k,param])?;
        if data.is_object() {
            let v = cx.get_named(data, &d.name)?;
            if !v.is_undefined() {
                let v = cx.to_number(v)?;
                with_host(cx, |vm,h| set_param_value(vm,h,param,v))?;
            }
        }
    }
    for key in ["channelCount", "channelCountMode", "channelInterpretation"] {
        let value = get(cx, key)?;
        if !value.is_undefined() { let k = cx.vm.atoms.intern(key); cx.set_v(node,k,value)?; }
    }
    Ok(node)
}

fn completion_port(vm: &mut Vm, h: &mut WebHost, page: PortId) -> JsValue {
    let port = crate::messaging_js::adopt_port(vm, h, page);
    crate::messaging_js::take_ports(h, &[page]);
    port
}

fn submit_module(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = this_ctx(cx, arg(args, 0))?;
    let root = cx.to_string(arg(args, 1))?;
    let rows = arg(args, 2).as_obj().and_then(|o| cx.vm.dense_elements(o));
    let Some(rows) = rows else { return Err(cx.vm.type_error("Expected a dense module graph array")); };
    let mut entries = HashMap::with_capacity(rows.len());
    for &row in rows {
        let Some([key, source, url]) = row.as_obj().and_then(|o| cx.vm.dense_elements(o)).map(Vec::as_slice)
            else { return Err(cx.vm.type_error("Expected a module graph entry")); };
        let (Some(key), Some(source), Some(url)) = (key.as_str_id(), source.as_str_id(), url.as_str_id())
            else { return Err(cx.vm.type_error("Module graph entries must contain strings")); };
        entries.insert(cx.vm.str_of(key).to_string(), (cx.vm.str_of(source).to_string(), cx.vm.str_of(url).to_string()));
    }
    let Some((source, url)) = entries.get(root.as_ref()).cloned()
        else { return Err(cx.vm.type_error("Missing worklet root module")); };
    let (vm, h) = host_parts(cx)?;
    let hub = h.config.port_hub.clone().ok_or_else(|| vm.type_error("Message ports unavailable"))?;
    let wake = h.sub.wiz.msg.wake.clone();
    let fuel = h.config.worklet_ops_budget;
    let faults = worklet::FaultSink { list: h.sub.audio.faults.clone(), wake: h.config.wake.clone() };
    let isolated = h.page.cross_origin_isolated();
    let Some(c) = h.sub.audio.ctxs.get_mut(&id).filter(|c| !c.closed()) else {
        return Err(h.dom_exception(vm, "InvalidStateError", "Audio context is closed"));
    };
    let scope = worklet_scope(c, hub.clone(), fuel, faults, isolated).map_err(|msg| vm.type_error(&msg))?;
    let (page, reply) = PendingWorkletPort::completion(hub, wake);
    scope.load(source, url, entries, move |result| reply.reply(result));
    Ok(completion_port(vm, h, page))
}
