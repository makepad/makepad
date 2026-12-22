//! `navigator.serviceWorker` (Service Workers §3.1-3.4): `ServiceWorkerContainer`,
//! `ServiceWorkerRegistration` and `ServiceWorker`, in a window realm with a secure http(s)
//! tuple origin; and `SwCacheState`, this lane's field of the platform subsystems (the realm's
//! cache operations, its window-client state, or the service worker side of its own realm).
//!
//! The window is a client of the profile's `ServiceWorkerRegistry`: `register()` and `update()`
//! queue a job there, and the answers, messages from workers and state changes come back in the
//! client's inbox, which `PageSession::step_sw_cache` reads once per turn (a lock, only when the
//! registry woke the page). Registration and worker objects keep their identity per realm; their
//! getters read the registry, and `statechange`, `updatefound` and `controllerchange` fire when a
//! change note arrives.
use crate::cache_js::CacheJsState;
use crate::csp::{Destination, Request};
use crate::events_js::{event_handlers, LiveEvent};
use crate::fetch_js::{option, Capability};
use crate::js_host::{accessor, arg, method, own, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, illegal, transfer_arg};
use crate::session::{Events, PageSession};
use crate::sw_registry::{ClientNote, RegShared, SwState, VerInfo};
use crate::sw_thread::SwScope;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId};
use makepad_web_net::{Origin, Url};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// The lane's per-realm state (`h.sub.sw_cache`).
#[derive(Default)]
pub(crate) struct SwCacheState {
    pub(crate) cache: CacheJsState,
    /// Set in a service worker's own realm.
    pub(crate) scope: Option<SwScope>,
    page: Option<PageSw>,
}

#[derive(Clone, Copy)]
enum Target { Reg(u64), Worker(u64) }

/// A window client's service worker objects and pending promises.
struct PageSw {
    registry: Arc<RegShared>,
    client_id: String,
    container: ObjId,
    /// The `navigator.serviceWorker` slot: in each window of the page, that window's container.
    container_slot: usize,
    /// Registration objects, with the installing version last seen (`updatefound`).
    regs: HashMap<u64, (ObjId, Option<u64>)>,
    /// `ServiceWorker` objects, with their script URL and the state last seen (`statechange`).
    workers: HashMap<u64, (ObjId, String, SwState)>,
    targets: HashMap<u64, Target>,
    jobs: HashMap<u64, Capability>,
    ready: Option<(Capability, bool)>,
    controller: Option<u64>,
}

impl SwCacheState {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool { self.cache.owns_class(class) }
    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        self.cache.mark_roots(tr);
        if let Some(s) = &self.scope { s.mark_roots(tr); }
        let Some(p) = &self.page else { return };
        tr.mark_obj(p.container);
        p.regs.values().for_each(|(o, _)| tr.mark_obj(*o));
        p.workers.values().for_each(|(o, _, _)| tr.mark_obj(*o));
        p.jobs.values().for_each(|c| c.trace(tr));
        if let Some((c, _)) = &p.ready { c.trace(tr); }
    }
    pub(crate) fn trace_object(&mut self, _: HostClassId, _: u64, _: &mut GcTracer<'_>) {}
    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) { self.cache.finalize_object(class, id); }
    pub(crate) fn shutdown(&mut self) {
        self.cache.shutdown();
        if let Some(s) = &mut self.scope { s.shutdown(); }
        if let Some(p) = self.page.take() { p.registry.remove_client(&p.client_id); }
    }
    pub(crate) fn has_pending_work(&self) -> bool {
        self.cache.has_pending_work() || self.page.as_ref().is_some_and(|p| p.registry.has_notes(&p.client_id))
    }
    pub(crate) fn next_wakeup(&self) -> Option<Duration> { self.has_pending_work().then_some(Duration::ZERO) }
}

fn page(h: &mut WebHost) -> Option<&mut PageSw> { h.sub.sw_cache.page.as_mut() }

/// Whether the calling realm may use the page's client and its objects: the page and its frames
/// are one client here, so a frame of another origin has no service workers.
fn is_client(vm: &Vm, h: &WebHost) -> bool { crate::frames_nav::realm_origin(vm, h).same_origin(&h.page.origin) }

fn target(vm: &Vm, h: &mut WebHost, t: JsValue) -> Option<Target> {
    let tid = h.try_id(vm, t, HostClass::EventTargetObj)?;
    page(h)?.targets.get(&tid).copied()
}

fn new_target(vm: &mut Vm, h: &mut WebHost, proto: &str, what: Target) -> ObjId {
    let tid = h.fresh_id();
    let obj = crate::idb_js::alloc_target(vm, h, proto, tid).as_obj().unwrap();
    if let Some(p) = page(h) { p.targets.insert(tid, what); }
    obj
}

/// The realm's one object for registration `reg`.
fn reg_obj(vm: &mut Vm, h: &mut WebHost, reg: u64) -> JsValue {
    if let Some((o, _)) = page(h).and_then(|p| p.regs.get(&reg)) { return JsValue::from_obj(*o); }
    let installing = page(h).and_then(|p| p.registry.info(reg)).and_then(|i| i.installing.map(|v| v.id));
    let obj = new_target(vm, h, "ServiceWorkerRegistration", Target::Reg(reg));
    if let Some(p) = page(h) { p.regs.insert(reg, (obj, installing)); }
    JsValue::from_obj(obj)
}

/// The realm's one `ServiceWorker` object for version `v`, or null.
fn worker_obj(vm: &mut Vm, h: &mut WebHost, v: Option<VerInfo>) -> JsValue {
    let Some(v) = v else { return JsValue::NULL };
    if let Some((o, _, _)) = page(h).and_then(|p| p.workers.get(&v.id)) { return JsValue::from_obj(*o); }
    let obj = new_target(vm, h, "ServiceWorker", Target::Worker(v.id));
    if let Some(p) = page(h) { p.workers.insert(v.id, (obj, v.script_url, v.state)); }
    JsValue::from_obj(obj)
}

/// WebIDL's receiver check for the members of `ServiceWorkerContainer`: `t` is the
/// `navigator.serviceWorker` of the page or one of its frames.
fn check_container(vm: &mut Vm, h: &mut WebHost, t: JsValue) -> JsResult<()> {
    let id = h.try_id(vm, t, HostClass::EventTargetObj);
    let Some(slot) = page(h).map(|p| p.container_slot) else { return Err(vm.type_error("Illegal invocation")) };
    let windows = std::iter::once(&h.nav_slots).chain(h.frames.isolated_realms.values().map(|r| &r.nav_slots));
    let mut containers = windows.filter_map(|slots| slots.get(slot));
    if id.is_some() && containers.any(|&c| h.try_id(vm, c, HostClass::EventTargetObj) == id) { Ok(()) } else { Err(vm.type_error("Illegal invocation")) }
}

fn reg_of(vm: &mut Vm, h: &mut WebHost, t: JsValue) -> JsResult<u64> {
    match target(vm, h, t) { Some(Target::Reg(r)) => Ok(r), _ => Err(vm.type_error("Illegal invocation")) }
}

/// A URL of this document's origin, resolved against its base.
fn same_origin_url(vm: &mut Vm, h: &WebHost, raw: &str, base: &Url, what: &str) -> JsResult<Url> {
    let mut url = Url::parse_with_base(raw, base).map_err(|_| vm.type_error(&format!("Invalid {what} URL")))?;
    if !matches!(url.scheme(), "http" | "https") { return Err(vm.type_error(&format!("The {what} URL must be http or https"))); }
    if !url.origin().same_origin(&crate::frames_nav::realm_origin(vm, h)) {
        return Err(h.dom_exception(vm, "SecurityError", &format!("The {what} URL must be of the document's origin")));
    }
    url.set_hash("");
    Ok(url)
}

/// Starts an update job for `script` and `scope`; `cap` resolves with the registration.
fn start_job(h: &mut WebHost, cap: Capability, script: Url, scope: Url) {
    let id = h.fresh_id();
    let spawner = h.worker.worker_client().for_service_worker();
    let Some(p) = page(h) else { return };
    p.jobs.insert(id, cap);
    p.registry.register(&p.client_id, id, script, scope, spawner);
}

fn register(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    Capability::start(cx, |cx, cap| {
        with_host(cx, |vm, h| check_container(vm, h, t))?;
        let raw = crate::trusted_types_js::verify_trusted_sink(cx, crate::trusted_types_js::TrustedKind::ScriptUrl, arg(a, 0), "ServiceWorkerContainer register")?;
        let scope = option(cx, arg(a, 1), "scope")?;
        let scope = if scope.is_undefined() { None } else { Some(cx.to_string(scope)?.to_string()) };
        let ty = option(cx, arg(a, 1), "type")?;
        if !ty.is_undefined() && &*cx.to_string(ty)? != "classic" {
            return Err(cx.vm.type_error("Module service workers are not supported"));
        }
        let (vm, h) = host_parts(cx)?;
        if !is_client(vm, h) { return Err(h.dom_exception(vm, "SecurityError", "A frame of another origin has no service workers")); }
        let base = realm_base(vm, h);
        let script = same_origin_url(vm, h, &raw, &base, "script")?;
        let scope = same_origin_url(vm, h, scope.as_deref().unwrap_or("./"), if scope.is_some() { &base } else { &script }, "scope")?;
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        h.settle_meta_policies(doc);
        if !h.csp_allows_request(doc, &Request::new(&script, Destination::Worker), Some(vm)) {
            return Err(h.dom_exception(vm, "SecurityError", "Content-Security-Policy refused the service worker"));
        }
        start_job(h, cap, script, scope);
        Ok(())
    })
}

/// The base URL of the calling realm's document.
fn realm_base(vm: &Vm, h: &WebHost) -> Url {
    crate::frames_nav::realm_doc(vm, h).map_or_else(|| h.page.base.clone(), |doc| h.document_base(doc))
}

/// `getRegistration(url)` (`list` false) or `getRegistrations()`.
fn get_registrations(cx: &mut JsContext, t: JsValue, a: &[JsValue], list: bool) -> JsResult<JsValue> {
    Capability::run(cx, |cx| {
        with_host(cx, |vm, h| check_container(vm, h, t))?;
        let raw = if list || arg(a, 0).is_undefined() { None } else { Some(cx.to_string(a[0])?.to_string()) };
        with_host(cx, |vm, h| {
            let own = crate::frames_nav::realm_doc(vm, h).map_or_else(|| h.page.url.clone(), |doc| h.document_url(doc));
            let url = match &raw { Some(raw) => same_origin_url(vm, h, raw, &realm_base(vm, h), "client")?, None => own };
            let origin = crate::frames_nav::realm_origin(vm, h);
            let client = is_client(vm, h);
            let Some(p) = page(h) else { return Ok(JsValue::UNDEFINED) };
            let ids = if client { p.registry.lookup(&origin, (!list).then_some(&url)) } else { Vec::new() };
            let objs: Vec<JsValue> = ids.into_iter().map(|id| reg_obj(vm, h, id)).collect();
            Ok(if list { JsValue::from_obj(vm.new_array(objs)) } else { objs.first().copied().unwrap_or(JsValue::UNDEFINED) })
        })
    })
}

/// The registration that controls (or would control) this document, once it has an active worker.
fn ready_registration(vm: &mut Vm, h: &mut WebHost) -> Option<JsValue> {
    let (url, origin) = (h.page.url.clone(), h.page.origin.clone());
    let p = page(h)?;
    let id = *p.registry.lookup(&origin, Some(&url)).first()?;
    p.registry.info(id)?.active?;
    Some(reg_obj(vm, h, id))
}

fn ready(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    // A promise attribute rejects where another would throw.
    if let Err(e) = with_host(cx, |vm, h| check_container(vm, h, t)) { return Capability::from_result(cx, Err(e)); }
    // It never settles for a frame that no worker can control.
    if !with_host(cx, |vm, h| Ok(is_client(vm, h)))? {
        let cap = Capability::new(cx)?;
        return Ok(JsValue::from_obj(with_host(cx, |vm, h| Ok(crate::frames_nav::window_object(vm, h, "serviceWorker ready", |_, _| cap.promise())))?));
    }
    if let Some(promise) = with_host(cx, |_, h| Ok(page(h).and_then(|p| p.ready.as_ref()).map(|(c, _)| c.promise())))? {
        return Ok(JsValue::from_obj(promise));
    }
    let cap = Capability::new(cx)?;
    let reg = with_host(cx, |vm, h| {
        if let Some(p) = page(h) { p.ready = Some((cap, false)); }
        Ok(ready_registration(vm, h))
    })?;
    if let Some(reg) = reg {
        with_host(cx, |_, h| { if let Some((_, done)) = page(h).and_then(|p| p.ready.as_mut()) { *done = true; } Ok(()) })?;
        cap.settle(cx, Ok(reg))?;
    }
    Ok(cap.value())
}

/// A frozen client stays registered, but only the currently visible realm
/// supplies the fetch pool's active controller.
pub(crate) fn bind_client(h: &WebHost) {
    h.config.shared_sw_registry.bind(h.sub.sw_cache.page.as_ref().map(|p| p.client_id.clone()));
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() || h.config.skip_service_worker { return; }
    h.config.shared_sw_registry.bind(None);
    let secure = own(vm, vm.global, "isSecureContext");
    if !vm.truthy(secure) || !matches!(h.page.url.scheme(), "http" | "https") || matches!(h.page.origin, Origin::Opaque(_)) { return; }
    if h.navigator_obj.is_none() { return; }
    let container = define_interface(vm, h, "ServiceWorkerContainer", "EventTarget", illegal);
    let reg = define_interface(vm, h, "ServiceWorkerRegistration", "EventTarget", illegal);
    let worker = define_interface(vm, h, "ServiceWorker", "EventTarget", illegal);
    event_handlers!(vm, container; "controllerchange", "message", "messageerror");
    event_handlers!(vm, reg; "updatefound");
    event_handlers!(vm, worker; "statechange", "error");
    method(vm, container, "register", 1, register);
    method(vm, container, "getRegistration", 0, |cx, t, a| get_registrations(cx, t, a, false));
    method(vm, container, "getRegistrations", 0, |cx, t, a| get_registrations(cx, t, a, true));
    method(vm, container, "startMessages", 0, |cx, t, _| with_host(cx, |vm, h| check_container(vm, h, t).map(|()| JsValue::UNDEFINED)));
    accessor(vm, container, "ready", Some(ready), None);
    accessor(vm, container, "controller", Some(|cx, t, _| with_host(cx, |vm, h| {
        check_container(vm, h, t)?;
        if !is_client(vm, h) { return Ok(JsValue::NULL); }
        let v = page(h).and_then(|p| p.registry.controller_of(&p.client_id));
        Ok(worker_obj(vm, h, v))
    })), None);
    accessor(vm, reg, "scope", Some(|cx, t, _| with_host(cx, |vm, h| {
        let r = reg_of(vm, h, t)?;
        let scope = page(h).and_then(|p| p.registry.info(r)).map(|i| i.scope).unwrap_or_default();
        Ok(vm.new_string(&scope))
    })), None);
    macro_rules! versions { ($($name:literal $field:ident),+) => {$(
        accessor(vm, reg, $name, Some(|cx, t, _| with_host(cx, |vm, h| {
            let r = reg_of(vm, h, t)?;
            let v = page(h).and_then(|p| p.registry.info(r)).and_then(|i| i.$field);
            Ok(worker_obj(vm, h, v))
        })), None);
    )+} }
    versions!("installing" installing, "waiting" waiting, "active" active);
    accessor(vm, reg, "updateViaCache", Some(|cx, t, _| with_host(cx, |vm, h| {
        reg_of(vm, h, t)?;
        Ok(vm.new_string("imports"))
    })), None);
    method(vm, reg, "update", 0, |cx, t, _| {
        Capability::start(cx, |cx, cap| {
            let (vm, h) = host_parts(cx)?;
            let r = reg_of(vm, h, t)?;
            let Some((script, scope)) = page(h).and_then(|p| p.registry.update_target(r)) else {
                return Err(h.dom_exception(vm, "InvalidStateError", "The registration was unregistered"));
            };
            start_job(h, cap, script, scope);
            Ok(())
        })
    });
    method(vm, reg, "unregister", 0, |cx, t, _| {
        let r = with_host(cx, |vm, h| {
            let r = reg_of(vm, h, t)?;
            Ok(JsValue::from_bool(page(h).is_some_and(|p| p.registry.unregister(r))))
        });
        Capability::from_result(cx, r)
    });
    accessor(vm, worker, "scriptURL", Some(|cx, t, _| with_host(cx, |vm, h| {
        let url = match target(vm, h, t) {
            Some(Target::Worker(v)) => page(h).and_then(|p| p.workers.get(&v)).map(|w| w.1.clone()).unwrap_or_default(),
            _ => return Err(vm.type_error("Illegal invocation")),
        };
        Ok(vm.new_string(&url))
    })), None);
    accessor(vm, worker, "state", Some(|cx, t, _| with_host(cx, |vm, h| {
        let Some(Target::Worker(v)) = target(vm, h, t) else { return Err(vm.type_error("Illegal invocation")) };
        let state = page(h).and_then(|p| p.registry.version_state(v)).unwrap_or(SwState::Redundant);
        Ok(vm.new_string(state.as_str()))
    })), None);
    method(vm, worker, "postMessage", 1, |cx, t, a| {
        let Some(Target::Worker(v)) = with_host(cx, |vm, h| Ok(target(vm, h, t)))? else { return Err(cx.vm.type_error("Illegal invocation")) };
        let transfer = transfer_arg(cx, arg(a, 1))?;
        let payload = crate::structured_wire::serialize_transfers(cx, arg(a, 0), &transfer, None)?;
        let (_, h) = host_parts(cx)?;
        if let Some(p) = page(h) { p.registry.post_to_worker(v, &p.client_id, payload); }
        Ok(JsValue::UNDEFINED)
    });
    let mut id = [0u8; 16];
    if (h.config.random_bytes)(&mut id).is_err() { id = h.fresh_id().to_le_bytes().repeat(2).try_into().unwrap_or_default(); }
    let registry = h.config.shared_sw_registry.shared.clone();
    let client_id = registry.add_client(id, &h.page.url, h.config.wake.clone(), h.worker.worker_client().for_service_worker());
    let tid = h.fresh_id();
    let obj = crate::idb_js::alloc_target(vm, h, "ServiceWorkerContainer", tid).as_obj().unwrap();
    let container_slot = h.nav_slots.len();
    crate::navigator_js::navigator_getter(vm, h, "serviceWorker", JsValue::from_obj(obj));
    let controller = registry.controller_of(&client_id).map(|v| v.id);
    h.sub.sw_cache.page = Some(PageSw {
        registry, client_id, container: obj, container_slot, regs: HashMap::new(), workers: HashMap::new(), targets: HashMap::new(),
        jobs: HashMap::new(), ready: None, controller,
    });
    bind_client(h);
}

/// Fires a plain `kind` event at `target`.
fn fire_simple(cx: &mut JsContext, target: ObjId, kind: &str) -> JsResult<()> {
    let ev = with_host(cx, |vm, h| Ok(h.new_event(vm, "Event", LiveEvent::new(kind, false, false, JsValue::NULL)).1))?;
    cx.root(ev);
    crate::events_js::dispatch(cx, JsValue::from_obj(target), ev).map(|_| ())
}

/// After a change note: `updatefound`, `statechange`, `controllerchange`, then `ready`.
fn state_changes(cx: &mut JsContext) -> JsResult<()> {
    let (found, changed, controller) = with_host(cx, |_, h| {
        let Some(p) = page(h) else { return Ok((vec![], vec![], None)) };
        let mut found = Vec::new();
        for (&id, (obj, last)) in p.regs.iter_mut() {
            let now = p.registry.info(id).and_then(|i| i.installing.map(|v| v.id));
            if now.is_some() && now != *last { found.push(*obj); }
            *last = now;
        }
        let mut changed = Vec::new();
        for (&id, (obj, _, last)) in p.workers.iter_mut() {
            let now = p.registry.version_state(id).unwrap_or(SwState::Redundant);
            if now != *last { *last = now; changed.push(*obj); }
        }
        let now = p.registry.controller_of(&p.client_id).map(|v| v.id);
        let controller = (now != p.controller).then_some(p.container);
        p.controller = now;
        Ok((found, changed, controller))
    })?;
    for obj in found { fire_simple(cx, obj, "updatefound")?; }
    for obj in changed { fire_simple(cx, obj, "statechange")?; }
    if let Some(c) = controller { fire_simple(cx, c, "controllerchange")?; }
    let ready = with_host(cx, |vm, h| {
        let waiting = page(h).and_then(|p| p.ready.as_ref()).filter(|(_, done)| !done).map(|(c, _)| *c);
        let Some(cap) = waiting else { return Ok(None) };
        let reg = ready_registration(vm, h);
        if reg.is_some() { if let Some((_, done)) = page(h).and_then(|p| p.ready.as_mut()) { *done = true; } }
        Ok(reg.map(|r| (cap, r)))
    })?;
    if let Some((cap, reg)) = ready { cap.settle(cx, Ok(reg))?; }
    Ok(())
}

impl PageSession {
    /// The lane's turn: cache answers, then the window client's inbox (job answers, state
    /// changes, then messages from service workers, each a task).
    pub(crate) fn step_sw_cache(&mut self, events: &mut Events) {
        self.step_cache_ops(events);
        let Some(p) = &self.host.sub.sw_cache.page else { return };
        if !p.registry.has_notes(&p.client_id) { return; }
        let (notes, container) = (p.registry.take_notes(&p.client_id), p.container);
        let mut jobs = Vec::new();
        let mut messages = Vec::new();
        let mut changed = false;
        for n in notes {
            match n {
                ClientNote::Job { job, result } => jobs.push((job, result)),
                ClientNote::Message { payload } => messages.push(payload),
                ClientNote::Changed => changed = true,
            }
        }
        self.run_js_task(events, |cx| {
            for (job, result) in jobs {
                let Some(cap) = with_host(cx, |_, h| Ok(page(h).and_then(|p| p.jobs.remove(&job))))? else { continue };
                // In the window that asked; once its document is gone the promise never settles.
                let owner = cap.owner();
                if !with_host(cx, |_, h| Ok(h.frame_task_live(owner)))? { continue; }
                let mark = cx.root_mark();
                cap.root(cx);
                let settled = crate::frames::with_frame(cx, Some(owner.frame), |cx| {
                    let value = with_host(cx, |vm, h| match result {
                        Ok(reg) => Ok(reg_obj(vm, h, reg)),
                        Err((name, message)) if name == "TypeError" => Err(vm.type_error(&message)),
                        Err((name, message)) => Err(h.dom_exception(vm, &name, &message)),
                    });
                    cap.settle(cx, value)
                });
                cx.root_reset(mark);
                settled?;
            }
            if changed { state_changes(cx)?; }
            Ok(())
        });
        let origin = self.host.page.origin.to_string();
        for payload in messages { self.deliver_message(container, payload, &origin, events); }
    }
}
