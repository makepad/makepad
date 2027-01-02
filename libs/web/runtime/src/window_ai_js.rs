#![forbid(unsafe_code)]
//! The embedder supplies a document-bound broker endpoint. No serialized
//! renderer option, page property or URL alone can grant local inference.
use crate::abort_js::{attach_abort_hook, parse_signal_opt, AbortHook};
use crate::fetch_js::option;
use crate::frames_nav::{caller_doc, realm_doc, realm_origin};
use crate::js_host::{accessor, arg, field, internal, method, own, host_parts, with_host, Capability, HostClass, WebHost};
use crate::messaging_js::{adopt_port, define_interface, illegal, take_ports};
use crate::streams_js::{close_stream, enqueue_chunk, error_stream, native_readable};
use crate::structured_wire::{WirePayload, WireValue};
use crate::transform_stream_js::{bound, QueueStrategy};
use crate::{AuthenticatedPeer, CapabilityBroker, CapabilityId, CapabilityScope, DocIncarnation,
    FrameId, PortEnvelope, PortHub, PortId, RuntimeConfig, TabHandle};
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{HostClassId, JsContext, JsException, JsValue, NativeCallback};
use makepad_web_net::Origin;
use makepad_web_types::ai::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, mpsc, atomic::{AtomicBool, Ordering}};

type Request = dyn Fn(&CapabilityScope, bool) -> Option<CapabilityId> + Send + Sync;

struct Policy {
    broker: Arc<CapabilityBroker>,
    peer: AuthenticatedPeer,
    tab: TabHandle,
    frame: FrameId,
    document: DocIncarnation,
    origin: Origin,
    quota: u64,
    request: Arc<Request>,
    claimed: AtomicBool,
}

impl Policy {
    fn scope(&self, task: Option<WindowAiTaskKind>) -> CapabilityScope {
        let (tab_id, frame_id, doc_incarnation, origin) = (self.tab, self.frame, self.document, self.origin.clone());
        match task {
            Some(kind) => CapabilityScope::WindowAi { tab_id, frame_id, doc_incarnation, origin, kind },
            None => CapabilityScope::WebNn { tab_id, frame_id, doc_incarnation, origin, vram_quota_bytes: self.quota },
        }
    }

    fn allows(&self, task: Option<WindowAiTaskKind>, prompt: bool) -> bool {
        let scope = self.scope(task);
        (self.request)(&scope, prompt).is_some_and(|id|
            self.broker.authorize(self.peer, id, CapabilityBroker::capability_time_ms(), |s| s == &scope).is_ok())
    }
}

impl RuntimeConfig {
    /// Bind one host-authorized document after setting the model and tensor services.
    /// The callback may request a decision only when its second argument is true.
    /// It must return a live broker grant, and return None on entry to private mode.
    pub fn bind_ai_document(&mut self, broker: Arc<CapabilityBroker>, peer: AuthenticatedPeer,
        tab: TabHandle, frame: FrameId, document: DocIncarnation, origin: Origin, private_sign_in: bool,
        vram_quota_bytes: u64, request: impl Fn(&CapabilityScope, bool) -> Option<CapabilityId> + Send + Sync + 'static) {
        if private_sign_in || matches!(origin, Origin::Opaque(_)) {
            self.window_ai = None;
            self.web_nn = None;
            self.speech = None;
            return;
        }
        let policy = Arc::new(Policy { broker, peer, tab, frame, document, origin, quota: vram_quota_bytes,
            request: Arc::new(request), claimed: AtomicBool::new(false) });
        let model = self.window_ai.take();
        self.window_ai = Some(Arc::new(DocumentAi::new(policy, model, self.web_nn.clone(), None)));
    }
}

pub(crate) fn secure_origin(vm: &mut Vm, h: &WebHost) -> JsResult<String> {
    let doc = realm_doc(vm, h).unwrap_or(h.page.doc);
    let origin = realm_origin(vm, h);
    if h.config.worker_scope.is_some() || !h.is_active_doc(doc) || matches!(origin, Origin::Opaque(_))
        || caller_doc(vm, h).is_some_and(|caller| caller != doc)
        || !crate::locks_js::secure_context(h) || doc != h.page.doc && !h.doc_policy(doc).secure {
        return Err(h.dom_exception(vm, "SecurityError", "A secure, active document is required"));
    }
    Ok(origin.to_string())
}

pub(crate) fn on_page_hide(vm: &mut Vm, h: &mut WebHost, cb: NativeCallback) {
    let add = own(vm, h.proto(vm, "EventTarget"), "addEventListener");
    let listener = vm.new_native_fn("", 1, cb, false);
    let event = vm.new_string("pagehide");
    let global = JsValue::from_obj(vm.global);
    JsContext::new(vm, Some(h)).call(add, global, &[event, JsValue::from_obj(listener), JsValue::TRUE])
        .expect("install page lifecycle listener before author scripts");
}

type Job = Box<dyn FnOnce() + Send>;

pub(crate) struct DocumentAi {
    policy: Arc<Policy>,
    model: Option<Arc<dyn WindowAiBackend>>,
    pub(crate) nn: Option<Arc<dyn WebNnBackend>>,
    pub(crate) tensors: Mutex<crate::webnn_js::Graphs>,
    class: Option<HostClassId>,
    sessions: Mutex<HashMap<u64, WindowAiSessionSpec>>,
    jobs: Mutex<Option<mpsc::SyncSender<Job>>>,
    retired: AtomicBool,
}

impl DocumentAi {
    fn new(policy: Arc<Policy>, model: Option<Arc<dyn WindowAiBackend>>, nn: Option<Arc<dyn WebNnBackend>>,
        class: Option<HostClassId>) -> Self {
        Self { policy, model, nn, class, sessions: Mutex::default(), tensors: Mutex::default(),
            jobs: Mutex::default(), retired: AtomicBool::new(false) }
    }

    pub(crate) fn class(&self) -> HostClassId { self.class.expect("installed AI document") }
    pub(crate) fn quota(&self) -> u64 { self.policy.quota }

    fn submit(&self, job: Job) -> Result<(), WindowAiError> {
        let mut jobs = self.jobs.lock().unwrap();
        if jobs.is_none() {
            // One outstanding request and one waiting for the worker. Backpressure
            // rejects excess requests before retaining any more page input.
            let (send, receive) = mpsc::sync_channel::<Job>(1);
            std::thread::Builder::new().name("web-inference".into()).spawn(move || {
                while let Ok(job) = receive.recv() { job(); }
            }).map_err(|_| WindowAiError::Unavailable)?;
            *jobs = Some(send);
        }
        jobs.as_ref().unwrap().try_send(job).map_err(|_| WindowAiError::QuotaExceeded)
    }

    fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        self.jobs.lock().unwrap().take();
        let sessions = std::mem::take(&mut *self.sessions.lock().unwrap());
        if let Some(model) = &self.model {
            for id in sessions.keys() { model.cancel_session(*id); model.destroy_session(*id); }
        }
        if let Some(nn) = &self.nn { self.tensors.lock().unwrap().clear(nn.as_ref()); }
    }
}

impl Drop for DocumentAi {
    fn drop(&mut self) { self.retire(); }
}

impl WindowAiBackend for DocumentAi {
    fn availability(&self, kind: WindowAiTaskKind, origin: &str) -> WindowAiAvailability {
        self.model.as_ref().map_or(WindowAiAvailability::Unavailable, |m| m.availability(kind, origin))
    }
    fn create_session(&self, spec: WindowAiSessionSpec) -> Result<u64, WindowAiError> {
        if self.retired.load(Ordering::Acquire) || spec.origin != self.policy.origin.to_string()
            || spec.context_id != self.policy.peer.context_id.0 {
            return Err(WindowAiError::PermissionDenied);
        }
        let model = self.model.as_ref().ok_or(WindowAiError::Unavailable)?;
        if model.availability(spec.kind, &spec.origin) != WindowAiAvailability::Available {
            return Err(WindowAiError::Unavailable);
        }
        if !self.policy.allows(Some(spec.kind), true) { return Err(WindowAiError::PermissionDenied); }
        let id = model.create_session(spec.clone())?;
        self.sessions.lock().unwrap().insert(id, spec);
        Ok(id)
    }
    fn prompt_stream(&self, id: u64, text: &str, send: &mut dyn FnMut(&str) -> bool) -> Result<WindowAiUsage, WindowAiError> {
        let kind = self.sessions.lock().unwrap().get(&id).ok_or(WindowAiError::InvalidSession)?.kind;
        if !self.policy.allows(Some(kind), false) { return Err(WindowAiError::PermissionDenied); }
        self.model.as_ref().ok_or(WindowAiError::Unavailable)?.prompt_stream(id, text, send)
    }
    fn cancel_session(&self, id: u64) {
        if self.sessions.lock().unwrap().contains_key(&id) {
            if let Some(model) = &self.model { model.cancel_session(id); }
        }
    }
    fn destroy_session(&self, id: u64) {
        if self.sessions.lock().unwrap().remove(&id).is_some() {
            if let Some(model) = &self.model { model.cancel_session(id); model.destroy_session(id); }
        }
    }
}

fn binding(h: &WebHost) -> Option<&DocumentAi> {
    (h.config.window_ai.as_deref()? as &dyn std::any::Any).downcast_ref()
}

pub(crate) fn document<'a>(vm: &mut Vm, h: &'a WebHost, feature: &str) -> JsResult<&'a DocumentAi> {
    let origin = secure_origin(vm, h)?;
    let Some(doc) = binding(h) else {
        return Err(h.dom_exception(vm, "NotSupportedError", "No document AI service"));
    };
    if doc.class.is_none() || doc.retired.load(Ordering::Acquire) || realm_doc(vm, h).is_some()
        || origin != doc.policy.origin.to_string() || !h.inherits_feature(h.page.doc, feature, false)
        || h.declared_permissions(h.page.doc).is_some_and(|p| p.allows(feature, &doc.policy.origin, &doc.policy.origin) == Some(false))
        || feature == "webnn" && !doc.policy.allows(None, false) {
        return Err(h.dom_exception(vm, "NotAllowedError", "No grant for this document"));
    }
    Ok(doc)
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() || !crate::locks_js::secure_context(h) { return; }
    if let Some(source) = binding(h) {
        if source.policy.origin == h.page.origin && !source.policy.claimed.swap(true, Ordering::AcqRel) {
            let class = vm.register_host_class("LocalInference");
            let doc = DocumentAi::new(source.policy.clone(), source.model.clone(), h.config.web_nn.clone(), Some(class));
            doc.tensors.lock().unwrap().class = Some(vm.register_host_class("MLResource"));
            h.config.window_ai = Some(Arc::new(doc));
            on_page_hide(vm, h, |cx, _, _| with_host(cx, |_, h| {
                if let Some(doc) = binding(h) { doc.retire(); }
                Ok(JsValue::UNDEFINED)
            }));
        }
    }
    let ai = vm.new_object();
    macro_rules! service {
        ($name:literal, $key:literal, $kind:ident, $action:literal, $stream:literal) => {{
            let p = define_interface(vm, h, $name, "", illegal);
            let ctor = own(vm, p, "constructor");
            field(vm, ai, $key, ctor);
            method(vm, ctor.as_obj().unwrap(), "availability", 0, |cx, _, _| availability(cx, WindowAiTaskKind::$kind));
            method(vm, ctor.as_obj().unwrap(), "create", 0, |cx, _, a| {
                let result = create(cx, WindowAiTaskKind::$kind, arg(a, 0), None);
                Capability::from_result(cx, result)
            });
            method(vm, p, $action, 1, |cx, t, a| {
                match generate(cx, t, a, WindowAiTaskKind::$kind, false) { Ok(p) => Ok(p), Err(e) => Capability::from_result(cx, Err(e)) }
            });
            method(vm, p, $stream, 1, |cx, t, a| generate(cx, t, a, WindowAiTaskKind::$kind, true));
            accessor(vm, p, "inputUsage", Some(|cx, t, _| with_host(cx, |vm, h| {
                let doc = document(vm, h, feature(WindowAiTaskKind::$kind))?;
                let (_, spec) = session(vm, doc, t)?;
                if spec.kind != WindowAiTaskKind::$kind { return Err(vm.type_error("Wrong model kind")); }
                Ok(internal(vm, t, 2))
            })), None);
            method(vm, p, "destroy", 0, |cx, t, _| destroy(cx, t));
            method(vm, p, "clone", 0, |cx, t, a| {
                let result = create(cx, WindowAiTaskKind::$kind, arg(a, 0), Some(t));
                Capability::from_result(cx, result)
            });
        }};
    }
    service!("LanguageModel", "languageModel", Prompt, "prompt", "promptStreaming");
    service!("Summarizer", "summarizer", Summarizer, "summarize", "summarizeStreaming");
    service!("Translator", "translator", Translator, "translate", "translateStreaming");
    service!("LanguageDetector", "languageDetector", LanguageDetector, "detect", "detectStreaming");
    field(vm, vm.global, "ai", JsValue::from_obj(ai));
}

fn feature(kind: WindowAiTaskKind) -> &'static str {
    match kind {
        WindowAiTaskKind::Prompt => "language-model", WindowAiTaskKind::Summarizer => "summarizer",
        WindowAiTaskKind::Translator => "translator", WindowAiTaskKind::LanguageDetector => "language-detector",
    }
}

fn availability(cx: &mut JsContext, kind: WindowAiTaskKind) -> JsResult<JsValue> {
    let result = with_host(cx, |vm, h| {
        let available = document(vm, h, feature(kind)).map_or(WindowAiAvailability::Unavailable,
            |doc| doc.availability(kind, &doc.policy.origin.to_string()));
        Ok(vm.new_string(match available {
            WindowAiAvailability::Available => "available", WindowAiAvailability::Downloading => "downloading",
            WindowAiAvailability::Downloadable => "downloadable", WindowAiAvailability::Unavailable => "unavailable",
        }))
    });
    Capability::from_result(cx, result)
}

fn error(vm: &mut Vm, h: &WebHost, e: WindowAiError) -> JsException {
    let name = match e {
        WindowAiError::PermissionDenied => "NotAllowedError", WindowAiError::Unavailable => "NotSupportedError",
        WindowAiError::InvalidSession => "InvalidStateError", WindowAiError::QuotaExceeded => "QuotaExceededError",
        WindowAiError::Timeout => "TimeoutError", WindowAiError::Aborted => "AbortError", _ => "OperationError",
    };
    h.dom_exception(vm, name, "Local model request failed")
}

fn session(vm: &mut Vm, doc: &DocumentAi, t: JsValue) -> JsResult<(u64, WindowAiSessionSpec)> {
    let Some((class, id)) = t.as_obj().and_then(|o| vm.host_data(o)) else {
        return Err(vm.type_error("Expected a model session"));
    };
    let spec = doc.sessions.lock().unwrap().get(&id).cloned().filter(|_| doc.class == Some(class))
        .ok_or_else(|| vm.type_error("Invalid model session"))?;
    Ok((id, spec))
}

fn name(kind: WindowAiTaskKind) -> &'static str {
    match kind {
        WindowAiTaskKind::Prompt => "LanguageModel", WindowAiTaskKind::Summarizer => "Summarizer",
        WindowAiTaskKind::Translator => "Translator", WindowAiTaskKind::LanguageDetector => "LanguageDetector",
    }
}

fn create(cx: &mut JsContext, kind: WindowAiTaskKind, options: JsValue, source: Option<JsValue>) -> JsResult<JsValue> {
    let signal = parse_signal_opt(cx, options)?;
    let mut string = |key| -> JsResult<Option<String>> {
        let v = option(cx, options, key)?;
        if v.is_undefined() { Ok(None) } else { Ok(Some(cx.to_string(v)?.to_string())) }
    };
    let (system_prompt, source_language, target_language) =
        (string("systemPrompt")?, string("sourceLanguage")?, string("targetLanguage")?);
    let obj = with_host(cx, |vm, h| {
        let doc = document(vm, h, feature(kind))?;
        if signal.is_some_and(|s| h.host_aborts.get(&s).is_none_or(|a| a.aborted)) {
            return Err(error(vm, h, WindowAiError::Aborted));
        }
        let spec = if let Some(t) = source {
            let (_, spec) = session(vm, doc, t)?;
            if spec.kind != kind { return Err(vm.type_error("Wrong model kind")); }
            spec
        } else {
            WindowAiSessionSpec { context_id: doc.policy.peer.context_id.0, origin: doc.policy.origin.to_string(),
                kind, system_prompt, source_language, target_language, max_input_tokens: 4096,
                max_output_tokens: 1024, timeout_ms: 30000 }
        };
        let quota = spec.max_input_tokens;
        let id = doc.create_session(spec).map_err(|e| error(vm, h, e))?;
        let proto = h.proto(vm, name(kind));
        let obj = vm.alloc_host_object(Some(proto), doc.class(), id, vec![
            JsValue::from_obj(proto), JsValue::UNDEFINED, JsValue::from_i32(0)]);
        field(vm, obj, "inputQuota", JsValue::from_f64(quota as f64));
        Ok(JsValue::from_obj(obj))
    })?;
    cx.root(obj);
    watch(cx, signal, obj, JsValue::UNDEFINED)?;
    Ok(obj)
}

fn watch(cx: &mut JsContext, signal: Option<u64>, t: JsValue, request: JsValue) -> JsResult<()> {
    let Some(id) = signal else { return Ok(()) };
    let f = bound(cx, |cx, _, a| {
        if a[1].is_undefined() || internal(cx.vm, a[0], 1) == a[1] { destroy(cx, a[0]) }
        else { Ok(JsValue::UNDEFINED) }
    }, &[t, request]);
    if !with_host(cx, |_, h| Ok(attach_abort_hook(h, id, AbortHook::Algorithm(f.as_obj().unwrap()))))? {
        destroy(cx, t)?;
        return with_host(cx, |vm, h| Err(error(vm, h, WindowAiError::Aborted)));
    }
    Ok(())
}

fn destroy(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let current = with_host(cx, |vm, h| {
        let Some(doc) = binding(h) else { return Ok(None) };
        let Ok((id, _)) = session(vm, doc, t) else { return Ok(None) };
        doc.destroy_session(id);
        Ok(Some(internal(vm, t, 1)))
    })?;
    if let Some(target) = current.filter(|v| v.is_object()) {
        settle(cx, t, target, Err(WindowAiError::Aborted))?;
    }
    Ok(JsValue::UNDEFINED)
}

fn settle(cx: &mut JsContext, session: JsValue, target: JsValue, result: Result<JsValue, WindowAiError>) -> JsResult<()> {
    cx.root(target);
    cx.vm.host_internal_mut(session.as_obj().unwrap()).unwrap()[1] = JsValue::UNDEFINED;
    let sid = with_host(cx, |vm, h| Ok(h.try_id(vm, target, HostClass::ReadableStream)))?;
    let (key, value) = match result {
        Ok(value) => ("resolve", value),
        Err(e) => {
            let ex = with_host(cx, |vm, h| Ok(error(vm, h, e)))?;
            let JsException::Thrown(v) = ex else { return Err(ex) };
            ("reject", v)
        }
    };
    if let Some(sid) = sid {
        if key == "resolve" { close_stream(cx, sid) } else { error_stream(cx, sid, value) }
    } else {
        let f = own(cx.vm, target.as_obj().unwrap(), key);
        cx.call(f, JsValue::UNDEFINED, &[value]).map(|_| ())
    }
}

struct Sender(Arc<PortHub>, PortId);
impl Drop for Sender {
    fn drop(&mut self) { self.0.close(self.1); }
}
impl Sender {
    fn post(&self, root: WireValue) -> bool {
        let payload = WirePayload { root, nodes: vec![], ports: vec![], stream_ports: 0 };
        self.0.post(self.1, PortEnvelope::new(payload, String::new()))
    }
}

fn generate(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: WindowAiTaskKind, stream: bool) -> JsResult<JsValue> {
    let text = cx.to_string(arg(a, 0))?.to_string();
    let signal = parse_signal_opt(cx, arg(a, 1))?;
    let (id, backend, policy, setter) = with_host(cx, |vm, h| {
        let doc = document(vm, h, feature(kind))?;
        let (id, spec) = session(vm, doc, t)?;
        if spec.kind != kind { return Err(vm.type_error("Wrong model kind")); }
        if internal(vm, t, 1).is_object() { return Err(error(vm, h, WindowAiError::InvalidSession)); }
        if !doc.policy.allows(Some(spec.kind), false) { return Err(error(vm, h, WindowAiError::PermissionDenied)); }
        let key = vm.atoms.intern("onmessage");
        let setter = h.frames.pristine_objs.get(&h.proto(vm, "MessagePort")).and_then(|p|
            p.props.iter().find_map(|&(atom, slot, _)| match slot {
                SlotValue::Accessor { set, .. } if atom == key => set, _ => None,
            })).ok_or_else(|| error(vm, h, WindowAiError::Unavailable))?;
        Ok((id, doc.model.clone().unwrap(), doc.policy.clone(), setter))
    })?;
    let (target, result) = if stream {
        let cancel = bound(cx, |cx, _, a| destroy(cx, a[0]), &[t]);
        let (_, obj) = native_readable(cx, false, QueueStrategy::default(), t, None, cancel.as_obj(), JsValue::UNDEFINED)?;
        (JsValue::from_obj(obj), JsValue::from_obj(obj))
    } else {
        let f = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).promise_with_resolvers))?;
        let cap = cx.call(JsValue::from_obj(f), JsValue::from_obj(cx.vm.realm.promise_ctor), &[])?;
        (cap, own(cx.vm, cap.as_obj().unwrap(), "promise"))
    };
    cx.root(target);
    watch(cx, signal, t, target)?;
    let (sender, port) = with_host(cx, |vm, h| {
        let hub = h.config.port_hub.clone().ok_or_else(|| error(vm, h, WindowAiError::Unavailable))?;
        let (rx, tx) = hub.create_entangled_pair(h.config.wake.clone(), None);
        let port = adopt_port(vm, h, rx);
        take_ports(h, &[rx]);
        Ok((Sender(hub, tx), port))
    })?;
    cx.root(port);
    let listener = bound(cx, receive, &[t, target]);
    cx.call(JsValue::from_obj(setter), port, &[listener])?;
    let (vm, h) = host_parts(cx)?;
    let doc = document(vm, h, feature(kind))?;
    doc.submit(Box::new(move || {
        let mut answer = String::new();
        let usage = backend.prompt_stream(id, &text, &mut |chunk| {
            if !policy.allows(Some(kind), false) { return false; }
            if stream { sender.post(WireValue::Str(chunk.into())) }
            else { answer.push_str(chunk); true }
        });
        match usage {
            Ok(usage) => {
                if !stream { sender.post(WireValue::Str(answer)); }
                sender.post(WireValue::Int(usage.input_tokens as i32));
            }
            Err(e) => { sender.post(WireValue::Int(match e {
                WindowAiError::QuotaExceeded => -2, WindowAiError::Timeout => -3, _ => -1,
            })); }
        }
    })).map_err(|e| error(vm, h, e))?;
    vm.host_internal_mut(t.as_obj().unwrap()).unwrap()[1] = target;
    Ok(result)
}

fn receive(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (t, target) = (a[0], a[1]);
    if internal(cx.vm, t, 1) != target { return Ok(JsValue::UNDEFINED); }
    let live = with_host(cx, |vm, h| {
        let Some(doc) = binding(h) else { return Ok(false) };
        let Ok((_, spec)) = session(vm, doc, t) else { return Ok(false) };
        Ok(document(vm, h, feature(spec.kind)).is_ok() && doc.policy.allows(Some(spec.kind), false))
    })?;
    if !live { return destroy(cx, t); }
    let data = crate::events_extra::message_data(cx, a[2])?;
    if let Some(n) = data.as_number() {
        let result = match n as i32 {
            -2 => Err(WindowAiError::QuotaExceeded), -3 => Err(WindowAiError::Timeout),
            n if n < 0 => Err(WindowAiError::Aborted),
            _ => {
                let usage = internal(cx.vm, t, 2).as_number().unwrap_or_default() + n;
                cx.vm.host_internal_mut(t.as_obj().unwrap()).unwrap()[2] = JsValue::from_f64(usage);
                Ok(own(cx.vm, target.as_obj().unwrap(), "answer"))
            }
        };
        settle(cx, t, target, result)?;
    } else if let Some(sid) = with_host(cx, |vm, h| Ok(h.try_id(vm, target, HostClass::ReadableStream)))? {
        enqueue_chunk(cx, sid, data)?;
    } else {
        field(cx.vm, target.as_obj().unwrap(), "answer", data);
    }
    Ok(JsValue::UNDEFINED)
}

#[cfg(feature = "rtc")]
pub(crate) fn allow_speech(vm: &mut Vm, h: &WebHost, prompt: bool) -> bool {
    let Ok(doc) = document(vm, h, "microphone") else { return false };
    let p = &doc.policy;
    let scope = CapabilityScope::AiMediaTap { tab_id: p.tab, frame_id: p.frame,
        doc_incarnation: p.document, audio: true, video: false };
    (p.request)(&scope, prompt).is_some_and(|id| p.broker.authorize(p.peer, id,
        CapabilityBroker::capability_time_ms(), |s| s == &scope).is_ok())
}
