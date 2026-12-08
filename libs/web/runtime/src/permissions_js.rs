#![forbid(unsafe_code)]
//! The Permissions API: `navigator.permissions.query({ name })` answering a `PermissionStatus`
//! (an `EventTarget` with `name`, `state` and `onchange`) read from the runtime's own policies
//! and permission stores, so a page sees what its next request would meet:
//!
//! - `camera`, `microphone`: `MediaDevicePolicy` and the host's cached per-origin decision
//!   (`prompt` when the host has none); `denied` without a media host or the `rtc` feature.
//! - `clipboard-read`: `ClipboardReadPolicy` and the clipboard host; `clipboard-write`: granted
//!   when there is a clipboard host (a write still needs a user gesture).
//! - `web-audio`: `WebAudioPolicy` and the profile's `WebAudioPermissionStore`.
//! - `persistent-storage`: granted in a secure context (storage is never evicted);
//!   `storage-access`: granted (no third-party storage partitioning).
//! - `display-capture`, `notifications`, `geolocation`: denied (no such capability).
//!
//! Any other name rejects with `TypeError`, as an unsupported `PermissionName` does.
use crate::events_js::idl;
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, internal, method, prop, with_host, HostClass, WebHost};
use crate::locks_js::secure_context;
use crate::messaging_js::{define_interface, illegal};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjectKind};
use makepad_web_types::{ClipboardReadPolicy, MediaDeviceKind, MediaDevicePolicy, PermissionScope, WebAudioPolicy};

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let status = define_interface(vm, h, "PermissionStatus", "EventTarget", illegal);
    accessor(vm, status, "name", Some(|cx, t, _| status_field(cx, t, 0)), None);
    accessor(vm, status, "state", Some(|cx, t, _| status_field(cx, t, 1)), None);
    accessor(vm, status, "onchange", Some(|cx, t, _| idl(cx, t, "change", None)), Some(|cx, t, a| idl(cx, t, "change", Some(arg(a, 0)))));
    let perms = define_interface(vm, h, "Permissions", "", illegal);
    method(vm, perms, "query", 1, query);
    let obj = vm.alloc_object(Some(perms), ObjectKind::Ordinary);
    crate::navigator_js::navigator_getter(vm, h, "permissions", JsValue::from_obj(obj));
}

fn status_field(cx: &mut JsContext, t: JsValue, slot: usize) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        h.receiver_id(vm, t, HostClass::EventTargetObj)?;
        Ok(internal(vm, t, slot))
    })
}

/// The state a request for `name` would meet now; `None` for an unsupported name.
pub(crate) fn permission_state(h: &WebHost, name: &str) -> Option<&'static str> {
    let c = &h.config;
    let origin = h.page.origin.to_string();
    let secure = secure_context(h);
    let pick = |granted: bool, prompt: bool| if granted { "granted" } else if prompt { "prompt" } else { "denied" };
    Some(match name {
        "camera" | "microphone" => {
            let kind = if name == "camera" { MediaDeviceKind::VideoInput } else { MediaDeviceKind::AudioInput };
            match &c.media_device_host {
                _ if !cfg!(feature = "rtc") || !secure && c.media_device_policy != MediaDevicePolicy::AllowAllForTests => "denied",
                _ if c.media_device_policy == MediaDevicePolicy::AllowAllForTests => "granted",
                None => "denied",
                Some(host) => match host.cached_permission(&origin, kind) {
                    Some(PermissionScope::Denied) => "denied",
                    Some(scope) => pick(scope.is_granted(), true),
                    None => "prompt",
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
        "display-capture" | "notifications" | "geolocation" => "denied",
        _ => return None,
    })
}

/// `navigator.permissions.query({ name })`.
fn query(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let result = query_inner(cx, arg(a, 0));
    cap.settle(cx, result)
}

fn query_inner(cx: &mut JsContext, desc: JsValue) -> JsResult<JsValue> {
    if !desc.is_object() { return Err(cx.vm.type_error("Permissions.query: the descriptor is not an object")); }
    let name = prop(cx, desc, "name")?;
    if name.is_undefined() { return Err(cx.vm.type_error("Permissions.query: the descriptor has no 'name'")); }
    let name = cx.to_string(name)?.to_string();
    with_host(cx, |vm, h| {
        let Some(state) = permission_state(h, &name) else {
            return Err(vm.type_error(&format!("The provided value '{name}' is not a valid enum value of type PermissionName")));
        };
        let tid = h.fresh_id();
        h.host_event_targets.insert(tid, Vec::new());
        let (n, s) = (vm.new_string(&name), vm.new_string(state));
        Ok(h.alloc_with_proto(vm, HostClass::EventTargetObj, h.protos["PermissionStatus"], tid, vec![n, s]))
    })
}
