//! WebAssembly JavaScript API. Host handles and captured intrinsics never come from script-visible
//! properties. Streaming uses the Response body consumer and the realm's Promise machinery.
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, internal, method, own, prop, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{adopt_port, take_ports, PortEnvelope, PortHub};
use crate::structured_wire::{PortId, WirePayload, WireValue};
use crate::wasm_host::{bound, host, invoke, run, WasmHost, EXCEPTION, FUNCTION, GLOBAL, INSTANCE, MEMORY, MODULE, TABLE, TAG};
use makepad_js::bigint::JsBigInt;
use makepad_js::error::JsResult;
use makepad_js::object::{SlotValue, TypedArrayKind};
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, NativeCallback, ObjId, ObjectClass, PropFlags};
use makepad_web_wasm::{compile, AddressLimits, CompiledModule, ExternType, ExternVal, GlobalType, TableType, Val, ValType, WasmError, WasmTag, HOST_REF_LIMIT, I31_TAG};
use std::collections::VecDeque;
use std::sync::{mpsc, Arc};

struct SharedMemory {
    block: Arc<makepad_js::SharedBlock>,
    worker_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl makepad_web_wasm::threads::SharedBytes for SharedMemory {
    fn as_any(&self) -> &dyn std::any::Any { self }
    fn len(&self) -> usize { self.block.byte_len() }

    fn access(&self, range: std::ops::Range<usize>, f: &mut dyn FnMut(&mut [u8])) -> bool {
        self.block.access(range, f)
    }

    fn grow(&self, expected: usize, new_len: usize) -> bool {
        self.block.grow_if_length(expected, new_len)
    }

    fn wait(&self, offset: usize, width: usize, expected: u64, ns: i64) -> Result<u32, makepad_web_wasm::TrapKind> {
        let cancel = self.worker_cancel.as_ref().ok_or(makepad_web_wasm::TrapKind::HostException)?;
        Ok(self.block.wait_word(offset, width, expected, ns, Some(cancel)))
    }

    fn notify(&self, offset: usize, count: u32) -> u32 {
        self.block.notify(offset, count as usize) as u32
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let (message_port, response) = (h.bootstrap_root_proto("MessagePort"), h.bootstrap_root_proto("Response"));
    let worker_cancel = h.config.worker_scope.as_ref().map(|_| h.js_abort.clone());
    let w = &mut h.sub.wasm;
    #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64"),
        any(target_os = "linux", target_os = "macos")))]
    makepad_web_wasm_jit::enable_guard_pages(&mut w.store);
    w.store.set_shared_allocator(Arc::new(move |len, max| {
        let block = makepad_js::SharedBlock::try_new(len, Some(max))?;
        Some(Arc::new(SharedMemory { block, worker_cancel: worker_cancel.clone() }))
    }));
    w.store.limits.max_gc_bytes = w.store.limits.max_gc_bytes.min(vm.budget.max_heap_bytes);
    let ns = vm.new_object();
    vm.define_tag(ns, "WebAssembly");
    let key = vm.atoms.intern("WebAssembly");
    vm.define_value(vm.global, key, JsValue::from_obj(ns), PropFlags::HIDDEN);
    h.frames.intrinsic_keys.push(key);

    w.classes = crate::wasm_host::WasmClasses::register(vm);
    let table: &[(&str, NativeCallback)] = &[
        (MODULE, |cx, _, a| { constructor(cx)?; compile_module(cx, arg(a, 0)) }),
        (INSTANCE, |cx, _, a| { constructor(cx)?; instantiate(cx, arg(a, 0), arg(a, 1)) }),
        (MEMORY, new_memory), (TABLE, new_table), (GLOBAL, new_global),
        (TAG, new_tag), (EXCEPTION, new_exception),
        ("Suspending", suspending),
        ("SuspendError", |cx, _, a| error_object(cx, a, "SuspendError")),
        ("CompileError", |cx, _, a| error_object(cx, a, "CompileError")),
        ("LinkError", |cx, _, a| error_object(cx, a, "LinkError")),
        ("RuntimeError", |cx, _, a| error_object(cx, a, "RuntimeError")),
    ];
    for &(kind, callback) in table {
        let is_error = kind.ends_with("Error");
        let parent = if is_error || kind == EXCEPTION { vm.realm.error_protos[0] } else { vm.realm.object_proto };
        let proto = vm.alloc_ordinary(Some(parent));
        let ctor = vm.new_native_fn(kind, if kind == EXCEPTION { 2 } else { 1 }, callback, true);
        let name = vm.new_string(kind);
        if is_error {
            vm.define_value(proto, Atom::NAME, name, PropFlags::HIDDEN);
        } else {
            vm.define_tag(proto, &format!("WebAssembly.{kind}"));
        }
        let key = vm.atoms.intern(kind);
        vm.define_value(ns, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        w.install_proto(kind, proto);
    }
    let key = vm.atoms.new_private("WebAssembly.Suspending".into());
    w.intrinsics.insert("suspendingKey", vm.alloc_boxed_primitive(None, JsValue::private_key(key)));
    method(vm, ns, "promising", 1, promising);
    let module_ctor = own(vm, w.bootstrap_root_proto(MODULE), "constructor").as_obj().unwrap();
    method(vm, module_ctor, "imports", 1, |cx, _, a| describe(cx, arg(a, 0), true));
    method(vm, module_ctor, "exports", 1, |cx, _, a| describe(cx, arg(a, 0), false));
    method(vm, module_ctor, "customSections", 2, custom_sections);
    accessor(vm, ns, "JSTag", Some(|cx, _, _| host(cx, |vm, w| Ok(JsValue::from_obj(w.js_tag(vm).1)))), None);
    method(vm, w.bootstrap_root_proto(EXCEPTION), "is", 1, exception_is);
    method(vm, w.bootstrap_root_proto(EXCEPTION), "getArg", 2, exception_arg);
    accessor(vm, w.bootstrap_root_proto(EXCEPTION), "stack", Some(|cx, t, _| {
        require(cx, t, EXCEPTION)?;
        Ok(cx.vm.error_stack(t.as_obj().unwrap()).unwrap_or(JsValue::UNDEFINED))
    }), None);
    accessor(vm, w.bootstrap_root_proto(INSTANCE), "exports", Some(|cx, t, _| {
        require(cx, t, INSTANCE)?;
        Ok(internal(cx.vm, t, 0))
    }), None);
    accessor(vm, w.bootstrap_root_proto(MEMORY), "buffer", Some(|cx, t, _| {
        let i = require(cx, t, MEMORY)?;
        host(cx, |vm, w| {
            let Some(bytes) = w.store.memories[i].shared() else {
                return Ok(JsValue::from_obj(w.buffer(vm, i)?));
            };
            let backing = bytes.as_any().downcast_ref::<SharedMemory>()
                .ok_or_else(|| vm.type_error("Incompatible shared memory"))?;
            // One fixed-length SAB per published size. Keep it in a traced
            // slot so old views continue to alias the original prefix.
            let cached = internal(vm, t, 0);
            if cached.as_obj().and_then(|o| vm.shared_block(o)).is_some_and(|b| b.byte_len() == bytes.len()) {
                return Ok(cached);
            }
            vm.check_block_len(bytes.len())?;
            let buffer = JsValue::from_obj(vm.wrap_shared_buffer(backing.block.fixed_view()));
            let slots = vm.host_internal_mut(t.as_obj().unwrap()).unwrap();
            slots.clear();
            slots.push(buffer);
            Ok(buffer)
        })
    }), None);
    method(vm, w.bootstrap_root_proto(MEMORY), "grow", 1, memory_grow);
    accessor(vm, w.bootstrap_root_proto(TABLE), "length", Some(|cx, t, _| {
        let i = require(cx, t, TABLE)?;
        host(cx, |_, w| Ok(JsValue::number(w.store.tables[i].elements.len() as f64)))
    }), None);
    method(vm, w.bootstrap_root_proto(TABLE), "get", 1, table_get);
    method(vm, w.bootstrap_root_proto(TABLE), "set", 2, table_set);
    method(vm, w.bootstrap_root_proto(TABLE), "grow", 1, table_grow);
    accessor(vm, w.bootstrap_root_proto(GLOBAL), "value", Some(global_get), Some(global_set));
    method(vm, w.bootstrap_root_proto(GLOBAL), "valueOf", 0, global_get);
    method(vm, ns, "validate", 1, |cx, _, a| Ok(JsValue::from_bool(decode(cx, arg(a, 0))?.is_ok())));
    method(vm, ns, "compile", 1, |cx, _, a| compile_async(cx, arg(a, 0), None));
    method(vm, ns, "instantiate", 1, |cx, _, a| {
        let source = arg(a, 0);
        if !host(cx, |vm, w| Ok(w.id(vm, source, MODULE).is_some()))? {
            return compile_async(cx, source, Some(arg(a, 1)));
        }
        Capability::run(cx, |cx| {
            let m = module(cx, source)?;
            let handles = imports(cx, &m, arg(a, 1))?;
            let saved = JsValue::from_obj(cx.vm.new_array(handles));
            defer(cx, "linkInstance", source, vec![saved])
        })
    });
    method(vm, ns, "compileStreaming", 1, |cx, _, a| streaming(cx, a, false));
    method(vm, ns, "instantiateStreaming", 1, |cx, _, a| streaming(cx, a, true));
    w.intrinsics.insert("invoke", vm.new_native_fn("", 0, invoke, false));
    w.intrinsics.insert("linkInstance", vm.new_native_fn("", 0, |cx, source, a| {
        let m = module(cx, source)?;
        let elements = cx.vm.array_elements(a[0].as_obj().unwrap()).unwrap().to_vec();
        link(cx, m, elements)
    }, false));
    let key = vm.atoms.intern("onmessage");
    let Some((SlotValue::Accessor { set: Some(set), .. }, _)) = vm.get_own(message_port, key)
        else { unreachable!("MessagePort must be installed before WebAssembly"); };
    w.intrinsics.insert("listen", set);
    w.intrinsics.insert("startCompiler", vm.new_native_fn("", 0, |cx, _, _| {
        // A shared completion port belongs to the page even when a child is first to compile.
        crate::frames::with_frame(cx, Some(None), |cx| {
            let init = intrinsic(cx, "openCompilerPort")?;
            cx.call(init, JsValue::UNDEFINED, &[])
        })
    }, false));
    w.intrinsics.insert("openCompilerPort", vm.new_native_fn("", 0, open_compiler_port, false));
    w.intrinsics.insert("compiled", vm.new_native_fn("", 0, compiled, false));
    w.intrinsics.insert("responseBytes", vm.new_native_fn("", 1, response_bytes, false));
    w.intrinsics.insert("compileBytes", vm.new_native_fn("", 1, |cx, _, a| compile_async(cx, arg(a, 0), None), false));
    w.intrinsics.insert("instantiateBytes", vm.new_native_fn("", 1, |cx, imports, a| compile_async(cx, arg(a, 0), Some(imports)), false));
    for (name, obj) in [("resolve", vm.realm.promise_ctor), ("then", vm.realm.promise_proto), ("arrayBuffer", response)] {
        w.intrinsics.insert(name, own(vm, obj, name).as_obj().unwrap());
    }
    w.intrinsics.insert("Uint8Array", own(vm, vm.global, "Uint8Array").as_obj().unwrap());
    let typed = own(vm, vm.realm.typed_array_ctor, "prototype").as_obj().unwrap();
    for (receiver, key, saved) in [(response, "ok", "ok"), (response, "bodyUsed", "bodyUsed"),
        (response, "type", "type"), (typed, "byteLength", "typedLength"),
        (vm.realm.data_view_proto, "byteLength", "viewLength")] {
        let atom = vm.atoms.intern(key);
        let Some((SlotValue::Accessor { get: Some(f), .. }, _)) = vm.get_own(receiver, atom)
            else { unreachable!("built-in accessor missing during realm installation"); };
        w.intrinsics.insert(saved, f);
    }
}

fn constructor(cx: &mut JsContext) -> JsResult<()> {
    if cx.vm.native_new_target.is_undefined() { Err(cx.vm.type_error("WebAssembly constructor requires new")) }
    else { Ok(()) }
}

fn error_object(cx: &mut JsContext, args: &[JsValue], kind: &str) -> JsResult<JsValue> {
    let message = if arg(args, 0).is_undefined() { String::new() } else { cx.to_string(args[0])?.to_string() };
    host(cx, |vm, w| {
        let proto = w.proto(vm, kind).ok_or_else(|| vm.type_error("Missing Wasm realm prototype"))?;
        Ok(JsValue::from_obj(vm.new_error_with_proto(proto, kind, &message)))
    })
}

fn require(cx: &mut JsContext, v: JsValue, kind: &str) -> JsResult<usize> {
    host(cx, |vm, w| w.id(vm, v, kind).ok_or_else(|| vm.type_error(&format!("Expected WebAssembly.{kind}"))))
}

fn source_view(cx: &mut JsContext, v: JsValue) -> JsResult<Result<JsValue, WasmError>> {
    // Shared blocks keep their bytes outside the ArrayBuffer object's data vector. Snapshot
    // through the VM's intrinsic byte-array constructor so other agents can keep writing.
    let shared = v.as_obj().and_then(|obj| {
        let (buffer, offset, getter) = match cx.vm.object_class(obj) {
            ObjectClass::ArrayBuffer => (obj, 0, None),
            ObjectClass::TypedArray => {
                let view = cx.vm.typed_array_info(obj)?;
                (view.buffer, view.byte_offset, Some("typedLength"))
            }
            ObjectClass::DataView => {
                let view = cx.vm.data_view_info(obj)?;
                (view.buffer, view.byte_offset, Some("viewLength"))
            }
            _ => return None,
        };
        Some((buffer, offset, getter, cx.vm.shared_block(buffer)?.byte_len()))
    });
    let v = if let Some((buffer, byte_offset, getter, byte_len)) = shared {
        let len = if let Some(key) = getter {
            let f = intrinsic(cx, key)?;
            cx.call(f, v, &[])?.as_number().unwrap() as usize
        } else { byte_len };
        if len > host(cx, |_, w| Ok(w.store.limits.max_module_bytes))? {
            return Ok(Err(WasmError::CompileError("module byte limit")));
        }
        let kind = TypedArrayKind::Uint8;
        let view = cx.vm.alloc_typed_array(kind, buffer, byte_offset, len);
        let ctor = intrinsic(cx, "Uint8Array")?;
        cx.construct(ctor, &[JsValue::from_obj(view)], ctor)?
    } else { v };
    Ok(Ok(v))
}

fn decode(cx: &mut JsContext, v: JsValue) -> JsResult<Result<CompiledModule, WasmError>> {
    let v = match source_view(cx, v)? { Ok(v) => v, Err(e) => return Ok(Err(e)) };
    host(cx, |vm, w| {
        let Some(bytes) = vm.as_bytes_view(v) else { return Err(vm.type_error("Expected an attached BufferSource")); };
        Ok(compile(bytes, w.store.limits))
    })
}

fn check_compile(cx: &mut JsContext) -> JsResult<()> {
    let (vm, h) = host_parts(cx)?;
    let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
    if !h.csp_allows_compile(vm, doc, crate::csp::Compile::Wasm, "") {
        return Err(h.sub.wasm.error(vm, WasmError::CompileError("Content-Security-Policy refused to compile WebAssembly")));
    }
    Ok(())
}

fn compile_module(cx: &mut JsContext, v: JsValue) -> JsResult<JsValue> {
    check_compile(cx)?;
    let decoded = decode(cx, v)?;
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id() as usize;
    let w = &mut h.sub.wasm;
    let module = decoded.map_err(|e| w.error(vm, e))?;
    Ok(JsValue::from_obj(w.alloc_module(vm, id, Arc::new(module))))
}

struct CompileJob {
    bytes: Vec<u8>,
    limits: makepad_web_wasm::WasmLimits,
}

// Only the owned snapshot crosses threads. The capability and the import object
// stay in their document until the corresponding reply is delivered.
struct Request {
    cap: Capability,
    imports: Option<JsValue>,
    realm: makepad_js::RealmId,
    bytes: usize,
}

struct Worker {
    tx: mpsc::SyncSender<CompileJob>,
    active: Option<Request>,
}

type Reply = (usize, Result<Arc<CompiledModule>, WasmError>);

pub(crate) struct Compiler {
    hub: Arc<PortHub>,
    receiver: Option<PortId>,
    sender: PortId,
    workers: Vec<Worker>,
    done: mpsc::SyncSender<Reply>,
    replies: mpsc::Receiver<Reply>,
    waiting: VecDeque<(Request, CompileJob)>,
    pub(super) bytes: usize,
}

impl Drop for Compiler {
    fn drop(&mut self) {
        self.hub.close(self.sender);
        if let Some(port) = self.receiver { self.hub.close(port); }
    }
}

fn notify(hub: &PortHub, sender: PortId) -> bool {
    let payload = WirePayload { root: WireValue::Undefined, nodes: vec![], ports: vec![], stream_ports: 0 };
    hub.post(sender, PortEnvelope::new(payload, String::new()))
}

impl Compiler {
    fn new(hub: Arc<PortHub>, wake: Option<crate::WakeFn>) -> Option<Self> {
        // Keep capacity for other site work. An idle worker takes a single job
        // and cannot publish another reply until its previous one was consumed.
        let count = std::thread::available_parallelism().map_or(1, |n| n.get().min(2));
        let (receiver, sender) = hub.create_entangled_pair(wake, None);
        let (done, replies) = mpsc::sync_channel(count);
        let mut pool = Self { hub, receiver: Some(receiver), sender, workers: vec![], done, replies,
            waiting: VecDeque::new(), bytes: 0 };
        for i in 0..count {
            let (tx, rx) = mpsc::sync_channel::<CompileJob>(1);
            let done = pool.done.clone();
            let hub = pool.hub.clone();
            let started = std::thread::Builder::new().name("web-wasm".into()).spawn(move || {
                while let Ok(job) = rx.recv() {
                    let result = std::panic::catch_unwind(|| compile(&job.bytes, job.limits).map(Arc::new))
                        .unwrap_or(Err(WasmError::CompileError("Wasm compiler failed")));
                    drop(job);
                    if done.try_send((i, result)).is_err() || !notify(&hub, sender) { break; }
                }
            });
            if started.is_err() { break; }
            pool.workers.push(Worker { tx, active: None });
        }
        (!pool.workers.is_empty()).then_some(pool)
    }

    pub(crate) fn mark_roots(&self, tr: &mut makepad_js::GcTracer<'_>) {
        let active = self.workers.iter().filter_map(|w| w.active.as_ref());
        for r in active.chain(self.waiting.iter().map(|(r, _)| r)) {
            r.cap.trace(tr);
            if let Some(v) = r.imports { tr.mark_value(v); }
        }
    }

    fn dispatch(&mut self) {
        if self.receiver.is_some() { return; }
        for (i, worker) in self.workers.iter_mut().enumerate() {
            if worker.active.is_some() { continue; }
            let Some((request, job)) = self.waiting.pop_front() else { break };
            match worker.tx.try_send(job) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(job)) => {
                    self.waiting.push_front((request, job));
                    continue;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    let error = WasmError::CompileError("Wasm compiler disconnected");
                    if self.done.try_send((i, Err(error))).is_ok() { notify(&self.hub, self.sender); }
                }
            }
            worker.active = Some(request);
        }
    }
}

fn open_compiler_port(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let port = with_host(cx, |vm, h| {
        let Some(id) = h.sub.wasm.compiler.as_mut().and_then(|c| c.receiver.take()) else { return Ok(None) };
        let port = adopt_port(vm, h, id);
        take_ports(h, &[id]);
        Ok(Some(port))
    })?;
    if let Some(port) = port {
        cx.root(port);
        let listen = intrinsic(cx, "listen")?;
        let compiled = intrinsic(cx, "compiled")?;
        cx.call(listen, port, &[compiled])?;
        host(cx, |_, w| { if let Some(c) = &mut w.compiler { c.dispatch(); } Ok(()) })?;
    }
    Ok(JsValue::UNDEFINED)
}

fn compile_async(cx: &mut JsContext, source: JsValue, imports: Option<JsValue>) -> JsResult<JsValue> {
    Capability::start(cx, |cx, cap| {
        check_compile(cx)?;
        let view = source_view(cx, source)?;
        let start = with_host(cx, |vm, h| {
            let w = &mut h.sub.wasm;
            let view = view.map_err(|e| w.error(vm, e))?;
            let Some(len) = vm.as_bytes_view(view).map(<[u8]>::len) else {
                return Err(vm.type_error("Expected an attached BufferSource"));
            };
            if len > w.store.limits.max_module_bytes { return Err(w.error(vm, WasmError::CompileError("module byte limit"))); }
            let bytes = len.saturating_add(std::mem::size_of::<(Request, CompileJob)>());
            w.check_alloc(vm, bytes)?;
            let mut snapshot = Vec::new();
            snapshot.try_reserve_exact(len).map_err(|_| vm.range_error("Cannot copy Wasm bytecode"))?;
            snapshot.extend_from_slice(vm.as_bytes_view(view).unwrap());
            if w.compiler.is_none() {
                let hub = h.config.port_hub.clone().ok_or_else(|| vm.type_error("Message ports unavailable"))?;
                w.compiler = Compiler::new(hub, h.sub.wiz.msg.wake.clone());
            }
            let Some(c) = &mut w.compiler else { return Err(vm.range_error("Cannot start Wasm compiler")); };
            c.waiting.try_reserve(1).map_err(|_| vm.range_error("Cannot queue Wasm bytecode"))?;
            let start = c.receiver.is_some() && c.waiting.is_empty();
            c.bytes += bytes;
            let request = Request { cap, imports, realm: vm.current_realm(), bytes };
            c.waiting.push_back((request, CompileJob { bytes: snapshot, limits: w.store.limits }));
            c.dispatch();
            Ok(start)
        })?;
        if start {
            let queue = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).queue_microtask))?;
            let init = intrinsic(cx, "startCompiler")?;
            cx.call(JsValue::from_obj(queue), JsValue::UNDEFINED, &[init])?;
        }
        Ok(())
    })
}

fn compiled(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let reply = with_host(cx, |vm, h| {
        // Never expose the private port through window.event during import getters or promise reactions.
        h.events.current_events.remove(&vm.global);
        let Some(c) = &mut h.sub.wasm.compiler else { return Ok(None) };
        let Ok((i, result)) = c.replies.try_recv() else { return Ok(None) };
        let Some(request) = c.workers[i].active.take() else { return Ok(None) };
        c.bytes -= request.bytes;
        c.dispatch();
        Ok(h.frame_task_live(request.cap.owner()).then_some((request, result)))
    })?;
    let Some((request, result)) = reply else { return Ok(JsValue::UNDEFINED) };
    let cap = request.cap;
    cap.root(cx);
    if let Some(v) = request.imports { cx.root(v); }
    let frame = if request.realm.0 == 0 { None } else { cap.owner().frame };
    crate::frames::with_frame(cx, Some(frame), |cx| {
        if cx.vm.current_realm() != request.realm { return Ok(JsValue::UNDEFINED); }
        let module = with_host(cx, |vm, h| {
            let module = result.map_err(|e| h.sub.wasm.error(vm, e))?;
            let id = h.fresh_id() as usize;
            Ok(JsValue::from_obj(h.sub.wasm.alloc_module(vm, id, module)))
        });
        let result = module.and_then(|m| {
            cx.root(m);
            match request.imports { Some(imports) => instance_pair(cx, m, imports), None => Ok(m) }
        });
        cap.settle(cx, result)
    })
}

fn module(cx: &mut JsContext, v: JsValue) -> JsResult<Arc<CompiledModule>> {
    require(cx, v, MODULE)?;
    host(cx, |vm, w| Ok(w.module(vm, v).unwrap()))
}

fn describe(cx: &mut JsContext, source: JsValue, imports: bool) -> JsResult<JsValue> {
    let m = module(cx, source)?;
    let vm = &mut *cx.vm;
    let mut list = Vec::new();
    let mut add = |module: Option<&str>, name: &str, kind: &str| {
        let obj = vm.new_object();
        if let Some(m) = module { let text = vm.new_string(m); field(vm, obj, "module", text); }
        let name = vm.new_string(name);
        field(vm, obj, "name", name);
        let kind = vm.new_string(kind);
        field(vm, obj, "kind", kind);
        list.push(JsValue::from_obj(obj));
    };
    if imports {
        for i in m.imports() {
            add(Some(&i.module), &i.name, match i.ty { ExternType::Func(_) => "function", ExternType::Table(_) => "table",
                ExternType::Memory(_) => "memory", ExternType::Global(_) => "global", ExternType::Tag => "tag" });
        }
    } else {
        for e in m.exports() { add(None, &e.name, ["function", "table", "memory", "global", "tag"][e.kind as usize]); }
    }
    Ok(JsValue::from_obj(vm.new_array(list)))
}

fn custom_sections(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let m = module(cx, arg(a, 0))?;
    let name = cx.to_string(arg(a, 1))?.to_string();
    let mut out = vec![];
    for section in m.custom_sections(&name) {
        cx.vm.check_alloc(section.len())?;
        out.push(JsValue::from_obj(cx.vm.new_array_buffer(section.to_vec())));
    }
    Ok(JsValue::from_obj(cx.vm.new_array(out)))
}

pub(crate) fn from_js(cx: &mut JsContext, v: JsValue, ty: ValType) -> JsResult<Val> {
    Ok(match ty {
        ValType::I32 => Val::I32(cx.to_int32(v)?),
        ValType::I64 => {
            let b = cx.to_bigint(v)?;
            Val::I64(cx.vm.bigint_of(b).unwrap().to_i64_wrapping())
        }
        ValType::F32 => Val::F32(cx.to_number(v)? as f32),
        ValType::F64 => Val::F64(cx.to_number(v)?),
        ValType::V128 => return Err(cx.vm.type_error("v128 cannot cross the JavaScript boundary")),
        ValType::FuncRef => Val::FuncRef(if v.is_null() { None } else { Some(require(cx, v, FUNCTION)?) }),
        ValType::ExternRef if v.is_null() => Val::ExternRef(None),
        ValType::ExternRef => {
            if let Some(value) = host(cx, |vm, w| Ok(w.managed_value(vm, v)))? { return Ok(value); }
            // Trace every JS value (including primitives with a heap allocation) through one slot.
            let cell = cx.vm.alloc_boxed_primitive(None, v);
            if cell.0 >= HOST_REF_LIMIT { return Err(cx.vm.range_error("Wasm host reference space exhausted")); }
            cx.root(JsValue::from_obj(cell));
            Val::ExternRef(Some(cell.0))
        }
    })
}

pub(crate) fn to_js(cx: &mut JsContext, v: Val) -> JsResult<JsValue> {
    Ok(match v {
        Val::I32(n) => JsValue::from_i32(n), Val::I64(n) => cx.vm.new_bigint(JsBigInt::from_i64(n))?,
        Val::F32(n) => JsValue::number(n as f64), Val::F64(n) => JsValue::number(n),
        Val::V128(_) => return Err(cx.vm.type_error("v128 cannot cross the JavaScript boundary")),
        Val::FuncRef(None) | Val::ExternRef(None) => JsValue::NULL,
        Val::FuncRef(Some(f)) => host(cx, |vm, w| Ok(JsValue::from_obj(w.external(vm, ExternVal::Func(f)))))?,
        Val::ExternRef(Some(i)) => host(cx, |vm, w| {
            let value = w.store.host_reference(i);
            let Val::ExternRef(Some(id)) = value else { unreachable!() };
            if id < HOST_REF_LIMIT {
                vm.boxed_primitive(ObjId(id)).ok_or_else(|| vm.type_error("Invalid Wasm host reference"))
            } else if id >= I31_TAG {
                Ok(JsValue::from_i32((id << 1) as i32 >> 1))
            } else {
                Ok(JsValue::from_obj(w.managed(vm, value)))
            }
        })?,
    })
}

// A suspending import has a private, traced callable. No getter, proxy or
// prototype chain can manufacture the brand.
fn suspending_key(vm: &Vm, w: &WasmHost) -> Atom {
    vm.boxed_primitive(w.intrinsics["suspendingKey"]).unwrap().as_private_key().unwrap()
}

fn suspending(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    constructor(cx)?;
    let f = arg(args, 0);
    host(cx, |vm, w| {
        if !vm.is_callable(f) || w.id(vm, f, FUNCTION).is_some() {
            return Err(vm.type_error("Expected a JavaScript callable"));
        }
        let obj = vm.alloc_ordinary(w.proto(vm, "Suspending"));
        vm.define_value(obj, suspending_key(vm, w), f, PropFlags::NONE);
        Ok(JsValue::from_obj(obj))
    })
}

fn promising(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let export = arg(args, 0);
    let addr = require(cx, export, FUNCTION)?;
    host(cx, |vm, w| {
        let len = w.store.signature(addr).unwrap().params.len();
        let target = vm.new_native_fn("", 0, |cx, export, args| {
            Capability::run(cx, |cx| cx.call(export, JsValue::UNDEFINED, args))
        }, false);
        let obj = bound(vm, target, export, vec![]);
        vm.define_value(obj, Atom::LENGTH, JsValue::number(len as f64), PropFlags(PropFlags::CONFIGURABLE));
        Ok(JsValue::from_obj(obj))
    })
}

fn suspend_import(cx: &mut JsContext, callback: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let result = cx.call(callback, JsValue::UNDEFINED, args)?;
    // The synchronous invocation loop has no continuation owner. Never
    // silently coerce a Promise to a Wasm number or replay the import.
    if cx.vm.is_promise(result) {
        return Err(makepad_js::JsException::Thrown(error_object(cx, &[], "SuspendError")?));
    }
    Ok(result)
}

fn imports(cx: &mut JsContext, m: &CompiledModule, imports: JsValue) -> JsResult<Vec<JsValue>> {
    if !(imports.is_object() || imports.is_undefined() && m.imports().is_empty()) {
        return Err(cx.vm.type_error("Expected WebAssembly import object"));
    }
    let mut handles = Vec::with_capacity(m.imports().len());
    for import in m.imports() {
        let namespace = prop(cx, imports, &import.module)?;
        cx.root(namespace);
        if !namespace.is_object() { return Err(cx.vm.type_error("Expected WebAssembly import namespace")); }
        let v = prop(cx, namespace, &import.name)?;
        cx.root(v);
        let ext = match import.ty {
            ExternType::Tag => {
                if host(cx, |vm, w| Ok(w.tag(vm, v).is_none()))? {
                    return host(cx, |vm, w| Err(w.error(vm, WasmError::LinkError("Expected WebAssembly.Tag import"))));
                }
                handles.push(v);
                continue;
            }
            ExternType::Func(ty) => host(cx, |vm, w| {
                if let Some(f) = w.id(vm, v, FUNCTION) { return Ok(ExternVal::Func(f)); }
                let v = match v.as_obj().and_then(|o| vm.get_own(o, suspending_key(vm, w))) {
                    Some((SlotValue::Data(f), _)) => {
                        let target = vm.new_native_fn("", 0, suspend_import, false);
                        JsValue::from_obj(bound(vm, target, f, vec![]))
                    }
                    _ => v,
                };
                if !vm.is_callable(v) { return Err(w.error(vm, WasmError::LinkError("Expected callable import"))); }
                Ok(ExternVal::Func(w.store.add_host_func(m.signature(ty).unwrap().clone(), v.as_obj().unwrap().0 as u64)))
            })?,
            ExternType::Global(ty) if !ty.mutable && host(cx, |vm, w| Ok(w.id(vm, v, GLOBAL).is_none()))? => {
                if !ty.value.is_ref() && !(v.is_number() || v.is_bigint()) {
                    return host(cx, |vm, w| Err(w.error(vm, WasmError::LinkError("Expected numeric global import"))));
                }
                let val = from_js(cx, v, ty.value)?;
                host(cx, |vm, w| w.store.new_global(ty, val).map(ExternVal::Global).map_err(|e| w.error(vm, e)))?
            }
            ty => {
                let name = match ty { ExternType::Memory(_) => MEMORY, ExternType::Table(_) => TABLE, _ => GLOBAL };
                host(cx, |vm, w| {
                    let i = w.id(vm, v, name).ok_or_else(|| w.error(vm, WasmError::LinkError("Wrong Wasm import type")))?;
                    Ok(match ty { ExternType::Memory(_) => ExternVal::Memory(i), ExternType::Table(_) => ExternVal::Table(i), _ => ExternVal::Global(i) })
                })?
            }
        };
        let obj = host(cx, |vm, w| Ok(w.external(vm, ext)))?;
        handles.push(cx.root(JsValue::from_obj(obj)));
    }
    Ok(handles)
}

fn instantiate(cx: &mut JsContext, source: JsValue, input: JsValue) -> JsResult<JsValue> {
    let m = module(cx, source)?;
    let handles = imports(cx, &m, input)?;
    link(cx, m, handles)
}

fn link(cx: &mut JsContext, m: Arc<CompiledModule>, handles: Vec<JsValue>) -> JsResult<JsValue> {
    let (obj, start) = host(cx, |vm, w| {
        let mut values = Vec::with_capacity(handles.len());
        let mut tags = Vec::new();
        for (import, &v) in m.imports().iter().zip(&handles) {
            values.push(match import.ty {
                ExternType::Func(_) => ExternVal::Func(w.id(vm, v, FUNCTION).unwrap()),
                ExternType::Memory(_) => ExternVal::Memory(w.id(vm, v, MEMORY).unwrap()),
                ExternType::Table(_) => ExternVal::Table(w.id(vm, v, TABLE).unwrap()),
                ExternType::Global(_) => ExternVal::Global(w.id(vm, v, GLOBAL).unwrap()),
                ExternType::Tag => { tags.push(w.tag(vm, v).unwrap()); continue; }
            });
        }
        w.check_alloc(vm, m.initial_memory_bytes().saturating_add(m.initial_table_bytes()))?;
        let i = w.store.link_with_tags(m, &values, tags).map_err(|e| w.error(vm, e))?;
        let obj = w.instance(vm, i, handles);
        w.initialize(vm, i).map_err(|e| w.error(vm, e))?;
        Ok((obj, w.store.instances[i].start()))
    })?;
    let instance = cx.root(JsValue::from_obj(obj));
    if let Some(f) = start { run(cx, f, &[])?; }
    Ok(instance)
}

fn instance_pair(cx: &mut JsContext, m: JsValue, imports: JsValue) -> JsResult<JsValue> {
    let i = instantiate(cx, m, imports)?;
    let obj = cx.vm.new_object();
    field(cx.vm, obj, "module", m);
    field(cx.vm, obj, "instance", i);
    Ok(JsValue::from_obj(obj))
}

fn index(cx: &mut JsContext, v: JsValue) -> JsResult<u32> {
    let n = cx.to_number(v)?.trunc();
    if !(0.0..=u32::MAX as f64).contains(&n) { return Err(cx.vm.type_error("Expected an unsigned 32-bit index")); }
    Ok(n as u32)
}
fn limits(cx: &mut JsContext, desc: JsValue, addr: ValType) -> JsResult<AddressLimits> {
    let initial = prop(cx, desc, "initial")?;
    let min = address(cx, initial, addr)?;
    let maximum = prop(cx, desc, "maximum")?;
    let max = if maximum.is_undefined() { None } else { Some(address(cx, maximum, addr)?) };
    if max.is_some_and(|n| n < min) { return Err(cx.vm.range_error("Invalid Wasm limits")); }
    Ok(AddressLimits { addr, min, max })
}
fn value_type(cx: &mut JsContext, v: JsValue) -> JsResult<ValType> {
    Ok(match cx.to_string(v)?.to_string().as_str() {
        "i32" => ValType::I32, "i64" => ValType::I64, "f32" => ValType::F32, "f64" => ValType::F64,
        "v128" => ValType::V128,
        "externref" => ValType::ExternRef, "anyfunc" | "funcref" => ValType::FuncRef,
        _ => return Err(cx.vm.type_error("Unknown Wasm value type")),
    })
}

fn new_tag(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    constructor(cx)?;
    let parameters = prop(cx, arg(args, 0), "parameters")?;
    cx.root(parameters);
    let mut params = Vec::new();
    crate::web_apis::for_each_iterable(cx, parameters, |cx, v| {
        params.try_reserve(1).map_err(|_| cx.vm.range_error("Cannot allocate Wasm tag"))?;
        params.push(value_type(cx, v)?);
        Ok(())
    })?;
    host(cx, |vm, w| Ok(JsValue::from_obj(w.tag_object(vm, Arc::new(WasmTag::new(params))))))
}

/// Keep all elements rooted outside the iterator's per-step scope while coercing each value.
pub(crate) fn from_iterable(cx: &mut JsContext, source: JsValue, types: &[ValType]) -> JsResult<Vec<Val>> {
    let saved = cx.root_mark();
    cx.vm.temp_roots.try_reserve(types.len()).map_err(|_| cx.vm.range_error("Cannot allocate Wasm roots"))?;
    for _ in types { cx.root(JsValue::UNDEFINED); }
    let mut count = 0usize;
    crate::web_apis::for_each_iterable(cx, source, |cx, v| {
        if count < types.len() { cx.vm.temp_roots[saved + count] = v; }
        count += 1;
        Ok(())
    })?;
    if count != types.len() { return Err(cx.vm.type_error("Wrong number of Wasm values")); }
    let mut values = Vec::new();
    values.try_reserve_exact(count).map_err(|_| cx.vm.range_error("Cannot allocate Wasm values"))?;
    for (i, &ty) in types.iter().enumerate() {
        let value = cx.vm.temp_roots[saved + i];
        values.push(from_js(cx, value, ty)?);
    }
    Ok(values)
}

fn new_exception(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    constructor(cx)?;
    let tag = host(cx, |vm, w| w.tag(vm, arg(args, 0)).filter(|t| !w.is_js_tag(t))
        .ok_or_else(|| vm.type_error("Expected a user-defined WebAssembly.Tag")))?;
    let payload = from_iterable(cx, arg(args, 1), tag.params())?;
    let options = arg(args, 2);
    let trace = if options.is_nullish() { false } else {
        if !options.is_object() { return Err(cx.vm.type_error("Expected exception options")); }
        let value = prop(cx, options, "traceStack")?;
        cx.vm.truthy(value)
    };
    host(cx, |vm, w| {
        let value = w.store.new_exception(tag, payload).map_err(|e| match e {
            WasmError::Trap(makepad_web_wasm::TrapKind::HostException) => vm.type_error("Invalid exception payload"),
            _ => w.error(vm, e),
        })?;
        let obj = w.managed(vm, value);
        if trace {
            let stack = vm.capture_stack();
            vm.set_error_stack(obj, &stack);
        }
        Ok(JsValue::from_obj(obj))
    })
}

fn match_exception(cx: &mut JsContext, receiver: JsValue, tag: JsValue) -> JsResult<Option<Val>> {
    host(cx, |vm, w| {
        let Some(value) = w.managed_value(vm, receiver) else { return Err(vm.type_error("Expected WebAssembly.Exception")); };
        let Some((actual, _)) = w.store.exception(value) else { return Err(vm.type_error("Expected WebAssembly.Exception")); };
        let tag = w.tag(vm, tag).ok_or_else(|| vm.type_error("Expected WebAssembly.Tag"))?;
        Ok(Arc::ptr_eq(actual, &tag).then_some(value))
    })
}

fn exception_is(cx: &mut JsContext, receiver: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(match_exception(cx, receiver, arg(args, 0))?.is_some()))
}

fn exception_arg(cx: &mut JsContext, receiver: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let exn = match_exception(cx, receiver, arg(args, 0))?.ok_or_else(|| cx.vm.type_error("Exception tag mismatch"))?;
    let index = cx.to_uint32(arg(args, 1))? as usize;
    let value = host(cx, |vm, w| w.store.exception(exn).unwrap().1.get(index).copied()
        .ok_or_else(|| vm.range_error("Exception argument out of bounds")))?;
    to_js(cx, value)
}

fn new_memory(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    constructor(cx)?;
    let desc = arg(args, 0);
    let addr = address_type(cx, desc)?;
    let limits = limits(cx, desc, addr)?;
    let shared = prop(cx, desc, "shared")?;
    let shared = cx.vm.truthy(shared);
    if shared && limits.max.is_none() { return Err(cx.vm.type_error("Shared Wasm memory requires maximum")); }
    host(cx, |vm, w| {
        check_initial_memory(vm, w, limits)?;
        let i = if shared { w.store.new_shared_memory(limits) } else { w.store.new_memory(limits) }
            .map_err(|_| vm.range_error("Cannot allocate Wasm memory"))?;
        Ok(JsValue::from_obj(w.external(vm, ExternVal::Memory(i))))
    })
}
/// A descriptor's `address`: `"i64"` asks for 64-bit addresses, `"i32"` (the default) for 32-bit.
fn address_type(cx: &mut JsContext, desc: JsValue) -> JsResult<ValType> {
    let address = prop(cx, desc, "address")?;
    if address.is_undefined() { return Ok(ValType::I32); }
    match cx.to_string(address)?.to_string().as_str() {
        "i32" => Ok(ValType::I32),
        "i64" => Ok(ValType::I64),
        _ => Err(cx.vm.type_error("Unknown Wasm address type")),
    }
}
fn address(cx: &mut JsContext, v: JsValue, addr: ValType) -> JsResult<u64> {
    if addr == ValType::I32 { return index(cx, v).map(u64::from); }
    let b = cx.to_bigint(v)?;
    let big = cx.vm.bigint_of(b).unwrap();
    let (fits, value) = (!big.is_negative() && big.bit_len() <= 64, big.to_u64_wrapping());
    if !fits { return Err(cx.vm.type_error("Expected an unsigned 64-bit address")); }
    Ok(value)
}
fn check_initial_memory(vm: &mut Vm, w: &WasmHost, limits: AddressLimits) -> JsResult<()> {
    if limits.min > w.store.limits.max_memory_pages { return Err(vm.range_error("Wasm memory limit exceeded")); }
    let bytes = limits.initial_memory_bytes().ok_or_else(|| vm.range_error("Invalid Wasm memory size"))?;
    vm.check_block_len(bytes)?;
    w.check_alloc(vm, bytes)
}
fn memory_grow(cx: &mut JsContext, t: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, MEMORY)?;
    let addr = host(cx, |_, w| Ok(w.store.memories[i].limits.addr))?;
    let delta = address(cx, arg(args, 0), addr)?;
    host(cx, |vm, w| {
        let old = w.grow(vm, i, delta)?.ok_or_else(|| vm.range_error("Cannot grow Wasm memory"))?;
        if addr == ValType::I64 { vm.new_bigint(JsBigInt::from_u64(old)) }
        else { Ok(JsValue::number(old as f64)) }
    })
}

fn default_value(cx: &mut JsContext, args: &[JsValue], at: usize, ty: ValType) -> JsResult<Val> {
    match args.get(at) {
        Some(&v) => from_js(cx, v, ty),
        None if ty == ValType::ExternRef => from_js(cx, JsValue::UNDEFINED, ty),
        None => Ok(ty.zero()),
    }
}
fn new_table(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    constructor(cx)?;
    let desc = arg(args, 0);
    let element = prop(cx, desc, "element")?;
    let element = value_type(cx, element)?;
    if !element.is_ref() { return Err(cx.vm.type_error("Expected reference element type")); }
    let limits = limits(cx, desc, ValType::I32)?;
    let val = default_value(cx, args, 1, element)?;
    host(cx, |vm, w| {
        if limits.min > u64::from(w.store.limits.max_table_elements) { return Err(vm.range_error("Wasm table limit exceeded")); }
        w.check_alloc(vm, (limits.min as usize).saturating_mul(std::mem::size_of::<Val>()))?;
        let i = w.store.new_table(TableType { element, limits }, val).map_err(|_| vm.range_error("Cannot allocate Wasm table"))?;
        Ok(JsValue::from_obj(w.external(vm, ExternVal::Table(i))))
    })
}
fn table_get(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, TABLE)?;
    let at = index(cx, arg(a, 0))? as usize;
    let val = host(cx, |vm, w| w.store.tables[i].elements.get(at).copied().ok_or_else(|| vm.range_error("Wasm table index out of bounds")))?;
    to_js(cx, val)
}
fn table_set(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, TABLE)?;
    let at = index(cx, arg(a, 0))? as usize;
    let ty = host(cx, |_, w| Ok(w.store.tables[i].ty.element))?;
    let v = default_value(cx, a, 1, ty)?;
    host(cx, |vm, w| {
        if !w.store.accepts_table_value(i, v) { return Err(vm.type_error("Incompatible Wasm table element")); }
        *w.store.tables[i].elements.get_mut(at).ok_or_else(|| vm.range_error("Wasm table index out of bounds"))? = v;
        Ok(JsValue::UNDEFINED)
    })
}
fn table_grow(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, TABLE)?;
    let n = index(cx, arg(a, 0))?;
    let ty = host(cx, |_, w| Ok(w.store.tables[i].ty.element))?;
    let v = default_value(cx, a, 1, ty)?;
    host(cx, |vm, w| {
        w.check_alloc(vm, (n as usize).saturating_mul(std::mem::size_of::<Val>()))?;
        w.store.grow_table(i, n, v).map(|v| JsValue::number(v as f64))
            .ok_or_else(|| vm.range_error("Cannot grow Wasm table"))
    })
}
fn new_global(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    constructor(cx)?;
    let desc = arg(args, 0);
    let mutable = prop(cx, desc, "mutable")?;
    let mutable = cx.vm.truthy(mutable);
    let value = prop(cx, desc, "value")?;
    let value = value_type(cx, value)?;
    let val = default_value(cx, args, 1, value)?;
    host(cx, |vm, w| {
        let i = w.store.new_global(GlobalType { value, mutable }, val).map_err(|e| w.error(vm, e))?;
        Ok(JsValue::from_obj(w.external(vm, ExternVal::Global(i))))
    })
}
fn global_get(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, GLOBAL)?;
    let v = host(cx, |_, w| Ok(w.store.globals[i].value))?;
    to_js(cx, v)
}
fn global_set(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, GLOBAL)?;
    let ty = host(cx, |_, w| Ok(w.store.globals[i].ty))?;
    if !ty.mutable { return Err(cx.vm.type_error("Immutable Wasm global")); }
    let val = from_js(cx, arg(a, 0), ty.value)?;
    host(cx, |vm, w| {
        if !w.store.accepts_global_value(i, val) { return Err(vm.type_error("Incompatible Wasm global value")); }
        w.store.globals[i].value = val;
        Ok(JsValue::UNDEFINED)
    })
}

fn defer(cx: &mut JsContext, name: &str, this: JsValue, args: Vec<JsValue>) -> JsResult<JsValue> {
    let f = intrinsic(cx, name)?.as_obj().unwrap();
    let callback = JsValue::from_obj(bound(cx.vm, f, this, args));
    cx.root(callback);
    let resolve = intrinsic(cx, "resolve")?;
    let turn = cx.call(resolve, JsValue::from_obj(cx.vm.realm.promise_ctor), &[])?;
    let then = intrinsic(cx, "then")?;
    cx.call(then, turn, &[callback])
}

fn intrinsic(cx: &mut JsContext, key: &str) -> JsResult<JsValue> {
    let f = host(cx, |vm, w| {
        let f = w.intrinsics[key];
        if vm.current_realm().0 != 0 && matches!(key, "linkInstance" | "responseBytes" | "compileBytes" | "instantiateBytes" | "arrayBuffer") {
            return vm.clone_native_fn_in_current_realm(f).ok_or_else(|| vm.type_error("Invalid WebAssembly callback"));
        }
        Ok(f)
    })?;
    Ok(cx.root(JsValue::from_obj(f)))
}
fn response_bytes(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let resp = arg(a, 0);
    with_host(cx, |vm, h| {
        h.receiver_id(vm, resp, HostClass::Response)?;
        let headers = h.receiver_id(vm, internal(vm, resp, 0), HostClass::Headers)?;
        let mut types = h.host_headers[&headers].list().iter().filter(|(k, _)| k.eq_ignore_ascii_case("content-type"));
        let mime = types.next().map(|(_, v)| v.split(';').next().unwrap_or("").trim());
        if !mime.is_some_and(|s| s.eq_ignore_ascii_case("application/wasm")) || types.next().is_some() {
            return Err(vm.type_error("Expected application/wasm response"));
        }
        Ok(())
    })?;
    for (key, wanted) in [("ok", true), ("bodyUsed", false)] {
        let f = intrinsic(cx, key)?;
        let value = cx.call(f, resp, &[])?;
        if cx.vm.truthy(value) != wanted { return Err(cx.vm.type_error("Unusable WebAssembly response")); }
    }
    let f = intrinsic(cx, "type")?;
    let kind = cx.call(f, resp, &[])?;
    if !matches!(cx.to_string(kind)?.to_string().as_str(), "basic" | "cors" | "default") {
        return Err(cx.vm.type_error("Unusable WebAssembly response type"));
    }
    let f = intrinsic(cx, "arrayBuffer")?;
    cx.call(f, resp, &[])
}
fn streaming(cx: &mut JsContext, a: &[JsValue], instantiate: bool) -> JsResult<JsValue> {
    Capability::run(cx, |cx| {
        let resolve = intrinsic(cx, "resolve")?;
        let then = intrinsic(cx, "then")?;
        let bytes = intrinsic(cx, "responseBytes")?;
        let ctor = JsValue::from_obj(cx.vm.realm.promise_ctor);
        let source = cx.call(resolve, ctor, &[arg(a, 0)])?;
        cx.root(source);
        let body = cx.call(then, source, &[bytes])?;
        cx.root(body);
        let cb = if instantiate {
            let f = intrinsic(cx, "instantiateBytes")?.as_obj().unwrap();
            JsValue::from_obj(bound(cx.vm, f, arg(a, 1), vec![]))
        } else { intrinsic(cx, "compileBytes")? };
        cx.call(then, body, &[cb])
    })
}
