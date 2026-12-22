#![forbid(unsafe_code)]
//! The Permissions API: `navigator.permissions.query({ name })` answering a `PermissionStatus`
//! (an `EventTarget` with `name`, `state` and `onchange`). The state is read where the feature is
//! decided, so a page sees what its next request would meet:
//!
//! - `camera`, `microphone`: `MediaDevicePolicy` and the host's cached per-origin decision
//!   (`prompt` when the host has none); `denied` without a media host or the `rtc` feature.
//! - `clipboard-read`: `ClipboardReadPolicy` and the clipboard host; `clipboard-write`: granted
//!   when there is a clipboard host (a write still needs a user gesture).
//! - `web-audio`: `WebAudioPolicy` and the profile's `WebAudioPermissionStore`.
//! - `persistent-storage`: granted in a secure context (storage is never evicted);
//!   `storage-access`: granted (no third-party storage partitioning).
//! - The other registered names are the embedder's to decide ([`PageSession::set_permission`]).
//!   Until it has, `geolocation` is `prompt`, the state the standard gives a feature nobody
//!   decided on, and the rest (`notifications`, `push`, `midi`, sensors, ...) are `denied`, as
//!   the runtime has no such capability.
//!
//! A feature the frames above a document keep from it is `denied` there. A state that changed is
//! noticed on the next turn and fires `change`; a decision wakes the pages and workers it is
//! about. A status with a listener lives as long as its document.
//!
//! A document that is not fully active rejects with `InvalidStateError`; any other name rejects
//! with `TypeError`, as an unsupported `PermissionName` does.
use crate::doc_policy::ContainerPolicy;
use crate::events_js::{dispatch, event_handlers, LiveEvent};
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, internal, method, prop, host_parts, with_host, HostClass, WebHost};
use crate::locks_js::secure_context;
use crate::messaging_js::{define_interface, illegal};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, ObjId, PropFlags};
use makepad_web_dom::NodeId;
use makepad_web_net::{Origin, Url};
use makepad_web_types::{ClipboardReadPolicy, MediaDeviceKind, MediaDevicePolicy, PermissionScope, WebAudioPolicy};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

/// The features nothing in the runtime carries out: the embedder decides on them.
const EMBEDDER_DECIDES: [&str; 18] = [
    "accelerometer", "ambient-light-sensor", "background-fetch", "background-sync", "bluetooth", "display-capture", "geolocation",
    "gyroscope", "local-fonts", "magnetometer", "midi", "nfc", "notifications", "push", "screen-wake-lock", "speaker-selection",
    "window-management", "xr-spatial-tracking",
];

/// Those of every name a frame may use only where the frames above let it.
const POLICY_CONTROLLED: &[&str] = &[
    "accelerometer", "ambient-light-sensor", "bluetooth", "camera", "clipboard-read", "clipboard-write",
    "display-capture", "geolocation", "gyroscope", "local-fonts",
    "magnetometer", "microphone", "midi", "screen-wake-lock", "speaker-selection", "window-management", "xr-spatial-tracking",
];

/// Policy-controlled features with a default allowlist of `self`, in addition
/// to the names that can also be passed to `Permissions.query()`.
const SELF_FEATURES: &[&str] = &[
    "autoplay", "battery", "ch-device-memory", "ch-downlink", "ch-dpr", "ch-ect", "ch-prefers-color-scheme",
    "ch-prefers-reduced-motion", "ch-prefers-reduced-transparency", "ch-rtt", "ch-ua-arch", "ch-ua-bitness",
    "ch-ua-form-factors", "ch-ua-full-version", "ch-ua-full-version-list", "ch-ua-model", "ch-ua-platform-version",
    "ch-ua-wow64", "ch-viewport-height", "ch-viewport-width", "ch-width", "deferred-fetch", "encrypted-media", "fullscreen", "payment",
];
const EVERYWHERE_FEATURES: &[&str] = &[
    "ch-ua", "ch-ua-high-entropy-values", "ch-ua-mobile", "ch-ua-platform", "deferred-fetch-minimal",
    "media-playback-while-not-visible", "picture-in-picture", "sync-xhr",
];

fn features() -> impl Iterator<Item = (&'static str, bool)> {
    POLICY_CONTROLLED.iter().chain(SELF_FEATURES).map(|&name| (name, false))
        .chain(EVERYWHERE_FEATURES.iter().map(|&name| (name, true)))
}

struct Status {
    obj: ObjId,
    /// The document that asked; `None` once it is gone.
    doc: Option<NodeId>,
    name: String,
    state: &'static str,
}

/// The document's `PermissionStatus` objects by event target id, oldest first.
#[derive(Default)]
pub(crate) struct Permissions {
    policy_slot: Option<Atom>,
    screen_slot: Option<Atom>,
    statuses: BTreeMap<u64, Status>,
    seen: u64,
    /// Media and audio grants can change independently of the profile decisions.
    external: usize,
}

impl Status {
    fn external(&self) -> bool { matches!(self.name.as_str(), "camera" | "microphone" | "web-audio") }
}

impl Permissions {
    /// The statuses a listener waits at in an active document.
    pub(crate) fn awaited<'a>(&'a self, h: &'a WebHost) -> impl Iterator<Item = ObjId> + 'a {
        self.statuses.iter().filter(|(id, status)| status.doc.is_some_and(|doc| h.is_active_doc(doc))
            && h.host_event_targets.get(id).is_some_and(|listeners| !listeners.is_empty())).map(|(_, status)| status.obj)
    }

    pub(crate) fn finalize(&mut self, id: u64) {
        if self.statuses.remove(&id).is_some_and(|s| s.external()) { self.external -= 1; }
    }

    /// The slots of freed nodes are used again: no status may take a new document for its own.
    pub(crate) fn forget_docs(&mut self, freed: impl Fn(NodeId) -> bool) {
        for status in self.statuses.values_mut() { status.doc = status.doc.filter(|&doc| !freed(doc)); }
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let status = define_interface(vm, h, "PermissionStatus", "EventTarget", illegal);
    accessor(vm, status, "name", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::EventTargetObj)?;
        if !h.permissions.statuses.contains_key(&id) { return Err(vm.type_error("Illegal invocation")); }
        Ok(internal(vm, t, 0))
    })), None);
    accessor(vm, status, "state", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::EventTargetObj)?;
        let Some(status) = h.permissions.statuses.get(&id) else { return Err(vm.type_error("Illegal invocation")) };
        Ok(vm.new_string(status.state))
    })), None);
    event_handlers!(vm, status; "change");
    let perms = define_interface(vm, h, "Permissions", "", illegal);
    method(vm, perms, "query", 1, query);
    let obj = vm.alloc_ordinary(Some(perms));
    crate::navigator_js::navigator_getter(vm, h, "permissions", JsValue::from_obj(obj));
    h.permissions = Permissions::default();
    if h.config.worker_scope.is_none() {
        install_policy(vm, h);
        if secure_context(h) { install_screen_details(vm, h); }
    }
}

/// An element reflects its current attributes. The document in its browsing
/// context uses the container policy captured when navigation committed.
struct PolicyView {
    doc: NodeId,
    origin: Origin,
    frame: Option<(ContainerPolicy, Origin)>,
}

impl PolicyView {
    fn new(h: &WebHost, owner: NodeId) -> Self {
        let doc = h.owner_document(owner);
        let frame = (doc != owner).then(|| {
            let policy = h.container_policy(owner);
            let src = policy.src.clone().unwrap_or_else(Origin::opaque);
            (policy, src)
        });
        Self { doc, origin: h.document_origin(doc), frame }
    }

    fn allows(&self, h: &WebHost, feature: &str, target: Option<&Origin>) -> bool {
        let Some((_, everywhere)) = features().find(|&(name, _)| name == feature) else { return false };
        self.enabled(h, feature, everywhere, target)
    }

    fn enabled(&self, h: &WebHost, feature: &str, everywhere: bool, target: Option<&Origin>) -> bool {
        if !h.inherits_feature(self.doc, feature, everywhere) { return false; }
        let declared = |origin| h.declared_permissions(self.doc).and_then(|p| p.allows(feature, &self.origin, origin));
        if let Some((container, src)) = &self.frame {
            if declared(&self.origin) == Some(false) || declared(src) == Some(false) { return false; }
            if !container.allows(feature, src, &self.origin).unwrap_or_else(|| everywhere || src.same_origin(&self.origin)) { return false; }
            return target.is_none_or(|o| everywhere || src.same_origin(o));
        }
        let target = target.unwrap_or(&self.origin);
        declared(target).unwrap_or_else(|| everywhere || self.origin.same_origin(target))
    }

    fn allowlist(&self, h: &WebHost, feature: &str) -> Vec<String> {
        let Some((_, everywhere)) = features().find(|&(name, _)| name == feature) else { return Vec::new() };
        if !self.enabled(h, feature, everywhere, None) { return Vec::new(); }
        if self.frame.is_none() {
            if let Some(list) = h.declared_permissions(self.doc).and_then(|p| p.allowlist(feature, &self.origin)) { return list; }
        }
        let origin = self.frame.as_ref().map_or(&self.origin, |(_, src)| src);
        if everywhere { vec!["*".into()] } else { vec![origin.to_string()] }
    }
}

impl WebHost {
    pub(crate) fn policy_allows(&self, doc: NodeId, feature: &str) -> bool {
        PolicyView::new(self, doc).allows(self, feature, None)
    }
}

fn install_policy(vm: &mut Vm, h: &mut WebHost) {
    for name in ["fullscreenEnabled", "webkitFullscreenEnabled"] {
        accessor(vm, h.bootstrap_root_proto("Document"), name, Some(|cx, t, _| with_host(cx, |vm, h| {
            let doc = h.document_receiver(vm, t)?;
            Ok(JsValue::from_bool(h.policy_allows(doc, "fullscreen")))
        })), Some(|cx, t, _| with_host(cx, |vm, h| h.document_receiver(vm, t).map(|_| JsValue::UNDEFINED))));
    }
    let proto = define_interface(vm, h, "PermissionsPolicy", "", illegal);
    // The prototype roots the private name. Owner and view keep each other alive
    // without holding detached elements in a table on the host.
    let slot = vm.atoms.new_private("permissionsPolicy".into());
    vm.define_value(proto, slot, JsValue::UNDEFINED, PropFlags::NONE);
    h.permissions.policy_slot = Some(slot);
    accessor(vm, h.bootstrap_root_proto("Document"), "permissionsPolicy", Some(|cx, t, _| policy_object(cx, t, false)), None);
    accessor(vm, h.bootstrap_root_proto("HTMLIFrameElement"), "permissionsPolicy", Some(|cx, t, _| policy_object(cx, t, true)), None);
    method(vm, proto, "features", 0, |cx, t, _| {
        policy_owner(cx, t)?;
        let names = features().map(|(name, _)| cx.vm.new_string(name)).collect();
        Ok(JsValue::from_obj(cx.vm.new_array(names)))
    });
    method(vm, proto, "allowedFeatures", 0, |cx, t, _| {
        let owner = policy_owner(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        let policy = PolicyView::new(h, owner);
        let names = features().filter(|&(name, everywhere)| policy.enabled(h, name, everywhere, None))
            .map(|(name, _)| vm.new_string(name)).collect();
        Ok(JsValue::from_obj(vm.new_array(names)))
    });
    method(vm, proto, "allowsFeature", 1, |cx, t, a| {
        let owner = policy_owner(cx, t)?;
        crate::dom_bindings::require_args(cx, a, 1)?;
        let feature = cx.to_string(a[0])?;
        let target = match a.get(1).filter(|v| !v.is_undefined()) {
            Some(&v) => {
                let Ok(url) = Url::parse(&cx.to_string(v)?) else { return Ok(JsValue::FALSE) };
                Some(url.origin())
            }
            None => None,
        };
        with_host(cx, |_, h| Ok(JsValue::from_bool(PolicyView::new(h, owner).allows(h, &feature, target.as_ref()))))
    });
    method(vm, proto, "getAllowlistForFeature", 1, |cx, t, a| {
        let owner = policy_owner(cx, t)?;
        crate::dom_bindings::require_args(cx, a, 1)?;
        let feature = cx.to_string(a[0])?;
        let (vm, h) = host_parts(cx)?;
        let origins = PolicyView::new(h, owner).allowlist(h, &feature);
        let values = origins.iter().map(|s| vm.new_string(s)).collect();
        Ok(JsValue::from_obj(vm.new_array(values)))
    });
}

fn policy_object(cx: &mut JsContext, t: JsValue, iframe: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let owner = if iframe {
        let n = h.node(vm, t, HostClass::Node)?;
        if !h.page.dom.element_data(n).is_some_and(|e| e.is_html("iframe")) { return Err(vm.type_error("Illegal invocation")); }
        n
    } else { h.document_receiver(vm, t)? };
    let slot = h.permissions.policy_slot.expect("installed PermissionsPolicy");
    let obj = t.as_obj().unwrap();
    if let Some((SlotValue::Data(policy), _)) = vm.get_own(obj, slot) { return Ok(policy); }
    let proto = h.proto_for_realm(h.doc_realm_id(h.owner_document(owner)), "PermissionsPolicy");
    let view = vm.alloc_ordinary(Some(proto));
    vm.define_value(view, slot, t, PropFlags::NONE);
    vm.define_value(obj, slot, JsValue::from_obj(view), PropFlags::NONE);
    Ok(JsValue::from_obj(view))
}

fn policy_owner(cx: &mut JsContext, t: JsValue) -> JsResult<NodeId> {
    let (vm, h) = host_parts(cx)?;
    let slot = h.permissions.policy_slot.expect("installed PermissionsPolicy");
    let Some((SlotValue::Data(owner), _)) = t.as_obj().and_then(|o| vm.get_own(o, slot)) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    h.node(vm, owner, HostClass::Node)
}

/// Window Management for the runtime's single logical screen. Its `ScreenDetailed` is a `Screen`
/// whose inherited members read the same live values as `window.screen`, including after resize.
fn install_screen_details(vm: &mut Vm, h: &mut WebHost) {
    let details = define_interface(vm, h, "ScreenDetails", "EventTarget", illegal);
    let display = define_interface(vm, h, "ScreenDetailed", "Screen", illegal);
    let slot = vm.atoms.new_private("screenDetails".into());
    vm.define_value(details, slot, JsValue::UNDEFINED, PropFlags::NONE);
    h.permissions.screen_slot = Some(slot);
    accessor(vm, details, "screens", Some(|cx, t, _| screens(cx, t, false)), None);
    accessor(vm, details, "currentScreen", Some(|cx, t, _| screens(cx, t, true)), None);
    event_handlers!(vm, details; "screenschange", "currentscreenchange");
    macro_rules! attributes {
        ($($name:literal),*) => { $(accessor(vm, display, $name, Some(|cx, t, _| screen_value(cx, t, $name)), None);)* };
    }
    attributes!("availLeft", "availTop", "left", "top", "isPrimary", "isInternal", "devicePixelRatio", "label");
    method(vm, vm.global, "getScreenDetails", 0, get_screen_details);
}

fn get_screen_details(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Capability::run(cx, |cx| {
        let (vm, h) = host_parts(cx)?;
        let (frame, _) = crate::frame_proxy::require_same_origin_window(vm, h, t)?;
        let doc = if t.is_nullish() { crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc) }
            else if let Some(frame) = frame {
                let Some(state) = h.frames.by_iframe.get(&frame) else {
                    return Err(h.dom_exception(vm, "InvalidStateError", "The window is detached"));
                };
                state.doc
            } else { h.page.doc };
        if !h.is_active_doc(doc) { return Err(h.dom_exception(vm, "InvalidStateError", "The document is not fully active")); }
        if permission_state(h, doc, "window-management") != Some("granted") {
            return Err(h.dom_exception(vm, "NotAllowedError", "Window management permission is required"));
        }
        let slot = h.permissions.screen_slot.expect("installed ScreenDetails");
        let document = h.wrap_node(vm, doc);
        let owner = document.as_obj().unwrap();
        if let Some((SlotValue::Data(details), _)) = vm.get_own(owner, slot) { return Ok(details); }
        let mark = vm.temp_roots.len();
        vm.temp_roots.push(document);
        let realm = h.doc_realm_id(doc);
        let [orientation, screen, proto] = ["ScreenOrientation", "ScreenDetailed", "ScreenDetails"].map(|name| h.proto_for_realm(realm, name));
        let orientation = event_target(vm, h, orientation, doc, vec![]);
        vm.temp_roots.push(orientation);
        let display = h.alloc_with_proto(vm, HostClass::Screen, screen, 0, vec![orientation]);
        vm.temp_roots.push(display);
        // The `ScreenDetailed` brand: what `Screen` has besides.
        vm.define_value(display.as_obj().unwrap(), slot, JsValue::TRUE, PropFlags::NONE);
        let array = vm.new_array(vec![display]);
        vm.temp_roots.push(JsValue::from_obj(array));
        vm.freeze_object(array);
        let details = event_target(vm, h, proto, doc, vec![document, display, JsValue::from_obj(array)]);
        vm.define_value(owner, slot, details, PropFlags::NONE);
        vm.temp_roots.truncate(mark);
        Ok(details)
    })
}

/// A new event target of `doc` with `proto` and `internals`.
fn event_target(vm: &mut Vm, h: &mut WebHost, proto: ObjId, doc: NodeId, internals: Vec<JsValue>) -> JsValue {
    let id = h.fresh_id();
    h.host_event_targets.insert(id, Vec::new());
    h.events.target_owner_frame.insert(id, doc);
    h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, id, internals)
}

fn screens(cx: &mut JsContext, t: JsValue, current: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    h.receiver_id(vm, t, HostClass::EventTargetObj)?;
    let document = internal(vm, t, 0);
    let doc = h.document_receiver(vm, document)?;
    let slot = h.permissions.screen_slot.expect("installed ScreenDetails");
    if !matches!(vm.get_own(document.as_obj().unwrap(), slot), Some((SlotValue::Data(value), _)) if value == t) {
        return Err(vm.type_error("Illegal invocation"));
    }
    if h.is_active_doc(doc) { return Ok(internal(vm, t, if current { 1 } else { 2 })); }
    if current { return Ok(JsValue::NULL); }
    let empty = vm.new_array(Vec::new());
    vm.freeze_object(empty);
    Ok(JsValue::from_obj(empty))
}

fn screen_value(cx: &mut JsContext, t: JsValue, name: &str) -> JsResult<JsValue> {
    let dpi = with_host(cx, |vm, h| {
        h.receiver_id(vm, t, HostClass::Screen)?;
        let slot = h.permissions.screen_slot.expect("installed ScreenDetails");
        if t.as_obj().and_then(|o| vm.get_own(o, slot)).is_none() { return Err(vm.type_error("Illegal invocation")); }
        Ok(h.dpi)
    })?;
    match name {
        "left" | "top" => Ok(JsValue::number(0.)),
        "isPrimary" => Ok(JsValue::TRUE),
        "isInternal" => Ok(JsValue::FALSE),
        "devicePixelRatio" => Ok(JsValue::number(f64::from(dpi))),
        "label" => Ok(cx.vm.new_string("")),
        key => crate::platform_js::metric(cx, key),
    }
}

/// The state a request of `doc` for `name` would meet now; `None` for an unsupported name.
fn permission_state(h: &WebHost, doc: NodeId, name: &str) -> Option<&'static str> {
    let c = &h.config;
    let origin = h.document_origin(doc).to_string();
    let secure = if doc == h.page.doc { secure_context(h) } else { h.doc_policy(doc).secure };
    let pick = |granted: bool, prompt: bool| if granted { "granted" } else if prompt { "prompt" } else { "denied" };
    Some(match name {
        _ if POLICY_CONTROLLED.contains(&name) && !h.policy_allows(doc, name) => "denied",
        "camera" | "microphone" => {
            let kind = if name == "camera" { MediaDeviceKind::VideoInput } else { MediaDeviceKind::AudioInput };
            match &c.media_device_host {
                _ if !cfg!(feature = "rtc") || !secure && c.media_device_policy != MediaDevicePolicy::AllowAllForTests => "denied",
                _ if c.media_device_policy == MediaDevicePolicy::AllowAllForTests => "granted",
                None => "denied",
                Some(host) => match host.cached_permission(&origin, kind) {
                    Some(PermissionScope::Denied) => "denied",
                    Some(scope) => pick(scope.is_granted(), true),
                    None => pick(granted_for_now(h, &origin, kind), true),
                },
            }
        }
        "clipboard-read" => match c.clipboard_read_policy {
            _ if c.clipboard_host.is_none() || !secure => "denied",
            ClipboardReadPolicy::DenyAll => "denied",
            ClipboardReadPolicy::PromptPerOrigin => "prompt",
            ClipboardReadPolicy::AllowAllForTests => "granted",
        },
        "clipboard-write" => pick(c.clipboard_host.is_some() && secure, false),
        "web-audio" => match c.web_audio_policy {
            _ if !cfg!(feature = "audio") => "denied",
            WebAudioPolicy::Disabled => "denied",
            WebAudioPolicy::AllowAll => "granted",
            WebAudioPolicy::PromptPerOrigin => {
                pick(c.web_audio_permissions.as_ref().is_some_and(|s| s.is_allowed(WebAudioPolicy::PromptPerOrigin, &origin)), true)
            }
        },
        "persistent-storage" => pick(secure, false),
        "storage-access" => "granted",
        _ if EMBEDDER_DECIDES.contains(&name) && !secure => "denied",
        _ if EMBEDDER_DECIDES.contains(&name) => {
            let decisions = h.worker.signals().permissions.lock().unwrap_or_else(|e| e.into_inner());
            match EMBEDDER_DECIDES.iter().find(|&&n| n == name).and_then(|&n| decisions.get(&(origin, n))) {
                Some(&granted) => pick(granted, false),
                None => pick(false, name == "geolocation"),
            }
        }
        _ => return None,
    })
}

/// Whether the user let this document use a device of `kind`, with no decision kept for later.
#[cfg(feature = "rtc")]
fn granted_for_now(h: &WebHost, origin: &str, kind: MediaDeviceKind) -> bool {
    h.sub.rtc.engine.as_ref().is_some_and(|e| e.privacy().has_grant(origin, kind))
}

#[cfg(not(feature = "rtc"))]
fn granted_for_now(_: &WebHost, _: &str, _: MediaDeviceKind) -> bool { false }

/// `navigator.permissions.query({ name })`.
fn query(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    Capability::run(cx, |cx| query_inner(cx, arg(a, 0)))
}

/// The names whose descriptor dictionary extends `PermissionDescriptor`, so `query` converts the
/// descriptor a second time, to that type.
const TYPED_DESCRIPTORS: [&str; 6] = ["camera", "clipboard-read", "clipboard-write", "midi", "push", "top-level-storage-access"];

fn query_inner(cx: &mut JsContext, desc: JsValue) -> JsResult<JsValue> {
    if !desc.is_object() { return Err(cx.vm.type_error("Permissions.query: the descriptor is not an object")); }
    let name = prop(cx, desc, "name")?;
    if name.is_undefined() { return Err(cx.vm.type_error("Permissions.query: the descriptor has no 'name'")); }
    let name = cx.to_string(name)?.to_string();
    if TYPED_DESCRIPTORS.contains(&name.as_str()) { prop(cx, desc, "name")?; }
    let (vm, h) = host_parts(cx)?;
    let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
    if !h.is_active_doc(doc) { return Err(h.dom_exception(vm, "InvalidStateError", "The document is not fully active")); }
    let Some(state) = permission_state(h, doc, &name) else {
        return Err(vm.type_error(&format!("The provided value '{name}' is not a valid enum value of type PermissionName")));
    };
    let tid = h.fresh_id();
    h.host_event_targets.insert(tid, Vec::new());
    h.events.target_owner_frame.insert(tid, doc);
    let (n, proto) = (vm.new_string(&name), h.proto(vm, "PermissionStatus"));
    let status = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, tid, vec![n]);
    let entry = Status { obj: status.as_obj().unwrap(), doc: Some(doc), name, state };
    if entry.external() { h.permissions.external += 1; }
    h.permissions.statuses.insert(tid, entry);
    if let Some(wake) = &h.config.wake { h.worker.signals().watch(wake); }
    Ok(status)
}

impl PageSession {
    /// Records what the user decided for the feature `name` on the shown page's origin; `None`
    /// takes the decision back. Every page and worker of the profile in this process sees it.
    /// Fails for a feature that is decided elsewhere (see the module) or unknown.
    pub fn set_permission(&self, name: &str, granted: Option<bool>) -> Result<(), &'static str> {
        let Some(&name) = EMBEDDER_DECIDES.iter().find(|&&n| n == name) else { return Err("the permission is not the embedder's to set") };
        if matches!(self.host.page.origin, Origin::Opaque(_)) { return Err("an opaque origin has no permissions"); }
        let key = (self.host.page.origin.to_string(), name);
        let signals = self.host.worker.signals();
        let mut decisions = signals.permissions.lock().unwrap_or_else(|e| e.into_inner());
        let previous = match granted {
            Some(granted) => decisions.insert(key, granted),
            None => decisions.remove(&key),
        };
        drop(decisions);
        if previous != granted { signals.permissions_changed(); }
        Ok(())
    }

    /// Takes back every decision of the profile that [`Self::set_permission`] recorded.
    pub fn forget_permissions(&self) {
        let signals = self.host.worker.signals();
        signals.permissions.lock().unwrap_or_else(|e| e.into_inner()).clear();
        signals.permissions_changed();
    }

    /// Fires `change` at every status whose state is not what it last showed.
    pub(crate) fn poll_permissions(&mut self, events: &mut Events) {
        let permissions = &mut self.host.permissions;
        if permissions.statuses.is_empty() { return; }
        let generation = self.host.worker.signals().permission_generation.load(Ordering::Acquire);
        let updated = permissions.seen != generation;
        if !updated && permissions.external == 0 { return; }
        permissions.seen = generation;
        let changed = |h: &WebHost, id: &u64| h.permissions.statuses.get(id)
            .filter(|status| updated || status.external()).and_then(|status| changed_state(h, status));
        let ids: Vec<u64> = self.host.permissions.statuses.keys().copied().filter(|id| changed(&self.host, id).is_some()).collect();
        for id in ids {
            // An earlier listener may have removed the frame, or the user decided again.
            let Some((doc, state)) = changed(&self.host, &id) else { continue };
            let status = self.host.permissions.statuses.get_mut(&id).unwrap();
            status.state = state;
            let status = JsValue::from_obj(status.obj);
            let shown = self.run_task_in(doc, events, |cx| {
                let mark = cx.root_mark();
                cx.root(status);
                let event = with_host(cx, |vm, h| Ok(h.new_event(vm, "Event", LiveEvent::new("change", false, false, JsValue::UNDEFINED)).1));
                let result = event.and_then(|event| dispatch(cx, status, event));
                cx.root_reset(mark);
                result.map(|_| ())
            });
            if !shown { return; }
        }
    }
}

/// The document of `status`, if active, and the state it meets now, if that is another one.
fn changed_state(h: &WebHost, status: &Status) -> Option<(NodeId, &'static str)> {
    let doc = status.doc.filter(|&doc| h.is_active_doc(doc))?;
    permission_state(h, doc, &status.name).filter(|&state| state != status.state).map(|state| (doc, state))
}
