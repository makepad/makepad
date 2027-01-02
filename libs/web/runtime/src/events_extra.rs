#![forbid(unsafe_code)]
//! Extra DOM Event subclasses (`UIEvent`, `FocusEvent`, `WheelEvent`, `CompositionEvent`,
//! `BeforeUnloadEvent`, `HashChangeEvent`, `StorageEvent`, `DragEvent`, `TextEvent`, etc.),
//! full `Document.createEvent` alias mapping, `window.event`, prefixed animation/transition
//! event handlers, and WHATWG DOM §2.9 3-phase click activation behavior.
use crate::dom_adapter::{is_checked, is_disabled, is_link};
use crate::events_js::{arg_or_null, dispatch, CloseFields, ExceptionFields, LegacyEventInit, LiveEvent, MessageFields, MotionFields};
use crate::anim_runtime::AnimKind;
use crate::form_build::input_type;
use crate::interaction::{form_owner, is_submit_button, labelled_control, pick_radio, set_checked};
use crate::js_host::{accessor, arg, field, member, method, host_parts, with_host, HostAction, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsException, JsValue, ObjId, PropFlags};
use makepad_web_dom::{Dom, ElementData, EventPathStep, Namespace, NodeId};
use makepad_web_net::Url;

pub(crate) fn create_event_class(lower: &str) -> Option<&'static str> {
    Some(match lower {
        "beforeunloadevent" => "BeforeUnloadEvent",
        "compositionevent" => "CompositionEvent",
        "customevent" => "CustomEvent",
        "devicemotionevent" => "DeviceMotionEvent",
        "deviceorientationevent" => "DeviceOrientationEvent",
        "dragevent" => "DragEvent",
        "event" | "events" | "htmlevents" | "svgevents" => "Event",
        "focusevent" => "FocusEvent",
        "hashchangeevent" => "HashChangeEvent",
        "keyboardevent" => "KeyboardEvent",
        "messageevent" => "MessageEvent",
        "mouseevent" | "mouseevents" => "MouseEvent",
        "storageevent" => "StorageEvent",
        "textevent" => "TextEvent",
        "uievent" | "uievents" => "UIEvent",
        _ => return None,
    })
}

pub(crate) fn is_ui_event_class(class: &str) -> bool {
    matches!(
        class,
        "UIEvent" | "FocusEvent" | "MouseEvent" | "WheelEvent" | "PointerEvent"
            | "DragEvent" | "KeyboardEvent" | "CompositionEvent" | "InputEvent" | "TextEvent" | "TouchEvent"
    )
}

pub(crate) fn is_mouse_event_class(class: &str) -> bool {
    matches!(class, "MouseEvent" | "WheelEvent" | "PointerEvent" | "DragEvent")
}

pub(crate) fn init_subclass_fields(cx: &mut JsContext, obj: ObjId, class: &str, init: JsValue) -> JsResult<()> {
    let keys: &[&str] = match class {
        "UIEvent" => &["view"],
        "FocusEvent" => &["view", "relatedTarget"],
        "PointerEvent" => &[
            "view", "ctrlKey", "shiftKey", "altKey", "metaKey",
            "screenX", "screenY", "clientX", "clientY",
            "movementX", "movementY", "button", "buttons", "relatedTarget",
            "pointerId", "pointerType", "isPrimary", "width", "height", "pressure",
        ],
        "MouseEvent" | "DragEvent" => &[
            "view", "ctrlKey", "shiftKey", "altKey", "metaKey",
            "screenX", "screenY", "clientX", "clientY", "button", "buttons", "relatedTarget",
            "movementX", "movementY",
        ],
        "WheelEvent" => &[
            "view", "ctrlKey", "shiftKey", "altKey", "metaKey",
            "screenX", "screenY", "clientX", "clientY", "button", "buttons", "relatedTarget",
            "deltaX", "deltaY", "deltaZ", "deltaMode",
        ],
        "KeyboardEvent" => &[
            "view", "ctrlKey", "shiftKey", "altKey", "metaKey",
            "key", "code", "location", "repeat", "isComposing", "charCode", "keyCode", "which",
        ],
        "CompositionEvent" | "TextEvent" => &["view", "data"],
        "InputEvent" => &["view", "data", "inputType", "isComposing"],
        "TransitionEvent" | "AnimationEvent" => return init_motion_fields(cx, obj, class, init),
        "CloseEvent" => {
            let raw = member(cx, init, "code")?;
            let code = if raw.is_undefined() { 0 } else { cx.to_number(raw).map(to_uint16)? };
            let raw = member(cx, init, "reason")?;
            let reason = if raw.is_undefined() { String::new() } else { cx.to_string(raw)?.to_string() };
            let raw = member(cx, init, "wasClean")?;
            let was_clean = cx.vm.truthy(raw);
            return with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, JsValue::from_obj(obj), HostClass::Event)?;
                h.live_events.get_mut(&id).unwrap().close = Some(Box::new(CloseFields { was_clean, code, reason }));
                Ok(())
            });
        }
        "MessageEvent" => {
            // Web IDL reads inherited dictionary members first, then these in name order.
            let raw = member(cx, init, "data")?;
            let data = if raw.is_undefined() { JsValue::NULL } else { raw };
            cx.root(data);
            let raw = member(cx, init, "lastEventId")?;
            let last_event_id = dom_string_or_empty(cx, raw)?;
            cx.root(last_event_id);
            let raw = member(cx, init, "origin")?;
            let origin = usv_string_or_empty(cx, raw)?;
            cx.root(origin);
            let raw = member(cx, init, "ports")?;
            let realm = cx.vm.current_realm();
            let ports = message_ports(cx, raw, realm)?;
            cx.root(ports);
            let raw = member(cx, init, "source")?;
            let source = message_source(cx, raw)?;
            let (vm, h) = host_parts(cx)?;
            let id = h.receiver_id(vm, JsValue::from_obj(obj), HostClass::Event)?;
            h.live_events.get_mut(&id).unwrap().message = Some(Box::new(MessageFields {
                data, last_event_id, origin, ports, source, realm,
            }));
            return Ok(());
        }
        "ProgressEvent" => {
            let lcr = member(cx, init, "lengthComputable")?;
            let lc = cx.vm.truthy(lcr);
            let lr = member(cx, init, "loaded")?;
            let loaded = if lr.is_undefined() { 0. } else { cx.to_number(lr)? };
            let tr = member(cx, init, "total")?;
            let total = if tr.is_undefined() { 0. } else { cx.to_number(tr)? };
            with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, JsValue::from_obj(obj), HostClass::Event)?;
                h.live_events.get_mut(&id).unwrap().progress = Some((lc, loaded, total));
                Ok(())
            })?;
            return Ok(());
        }
        "PromiseRejectionEvent" | "ErrorEvent" => {
            let fields = if class == "PromiseRejectionEvent" {
                let promise = member(cx, init, "promise")?;
                if !promise.is_object() { return Err(cx.vm.type_error("PromiseRejectionEvent requires a promise")); }
                cx.root(promise);
                ExceptionFields::Rejection { promise, reason: member(cx, init, "reason")? }
            } else {
                let raw = member(cx, init, "colno")?;
                let colno = cx.to_int32(raw)? as u32;
                let error = member(cx, init, "error")?;
                cx.root(error);
                let raw = member(cx, init, "filename")?;
                let filename = usv_string_or_empty(cx, raw)?;
                cx.root(filename);
                let raw = member(cx, init, "lineno")?;
                let lineno = cx.to_int32(raw)? as u32;
                let raw = member(cx, init, "message")?;
                let message = dom_string_or_empty(cx, raw)?;
                ExceptionFields::Error { message, filename, lineno, colno, error }
            };
            let (vm, h) = host_parts(cx)?;
            let id = h.receiver_id(vm, JsValue::from_obj(obj), HostClass::Event)?;
            h.live_events.get_mut(&id).unwrap().exception = Some(Box::new(fields));
            return Ok(());
        }
        "HashChangeEvent" => &["oldURL", "newURL"],
        "StorageEvent" => &["key", "oldValue", "newValue", "url", "storageArea"],
        "PopStateEvent" => &["state", "hasUAVisualTransition"],
        "PageTransitionEvent" => &["persisted"],
        "SubmitEvent" => &["submitter"],
        "FormDataEvent" => &["formData"],
        "ToggleEvent" => &["oldState", "newState"],
        "SnapEvent" => &["snapTargetBlock", "snapTargetInline"],
        "ContentVisibilityAutoStateChangeEvent" => &["skipped"],
        "SecurityPolicyViolationEvent" => &["blockedURI", "columnNumber", "disposition", "documentURI", "effectiveDirective",
            "lineNumber", "originalPolicy", "referrer", "sample", "sourceFile", "statusCode", "violatedDirective"],
        _ => &[],
    };
    for &key in keys {
        let raw = member(cx, init, key)?;
        let v = match key {
            "view" => {
                if raw.is_nullish() {
                    JsValue::NULL
                } else {
                    let is_win = with_host(cx, |vm, h| {
                        Ok(crate::frame_proxy::resolve_window_ctx(vm, h, raw).is_some())
                    })?;
                    if !is_win {
                        return Err(cx.vm.type_error("UIEvent view must be a Window or null"));
                    }
                    raw
                }
            }
            "relatedTarget" | "storageArea" | "submitter" | "state"
                | "snapTargetBlock" | "snapTargetInline" => {
                if raw.is_nullish() { JsValue::NULL } else { raw }
            }
            "data" if matches!(class, "CompositionEvent" | "TextEvent") => {
                let s = if raw.is_undefined() { String::new() } else { cx.to_string(raw)?.to_string() };
                cx.vm.new_string(&s)
            }
            "data" if class == "InputEvent" && raw.is_undefined() => JsValue::NULL,
            "formData" => with_host(cx, |vm, h| h.receiver_id(vm, raw, HostClass::FormData).map(|_| raw))?,
            "key" if class == "StorageEvent" => if raw.is_nullish() { JsValue::NULL } else { let s = cx.to_string(raw)?; cx.vm.new_string(&s) },
            "oldValue" | "newValue" => if raw.is_nullish() { JsValue::NULL } else { let s = cx.to_string(raw)?; cx.vm.new_string(&s) },
            "ctrlKey" | "shiftKey" | "altKey" | "metaKey" | "repeat" | "isComposing"
                | "wasClean" | "lengthComputable" | "persisted" | "isPrimary" | "hasUAVisualTransition" | "skipped" => JsValue::from_bool(cx.vm.truthy(raw)),
            "screenX" | "screenY" | "clientX" | "clientY" | "button" | "buttons"
                | "location" | "charCode" | "keyCode" | "which" | "deltaMode"
                | "offsetX" | "offsetY" | "movementX" | "movementY"
                | "pointerId" => {
                JsValue::number(if raw.is_undefined() { 0. } else { f64::from(cx.to_int32(raw)?) })
            }
            "statusCode" => JsValue::number(if raw.is_undefined() { 0. } else { f64::from(to_uint16(cx.to_number(raw)?)) }),
            "lineNumber" | "columnNumber" => JsValue::number(if raw.is_undefined() { 0. } else { f64::from(cx.to_int32(raw)? as u32) }),
            "disposition" => {
                let s = if raw.is_undefined() { "enforce".into() } else { cx.to_string(raw)?.to_string() };
                if s != "enforce" && s != "report" { return Err(cx.vm.type_error(&format!("'{s}' is no SecurityPolicyViolationEventDisposition"))); }
                cx.vm.new_string(&s)
            }
            "deltaX" | "deltaY" | "deltaZ" | "loaded" | "total" | "width" | "height" | "pressure" => {
                JsValue::number(if raw.is_undefined() { 0. } else { cx.to_number(raw)? })
            }
            "key" | "code" | "reason"
                | "oldURL" | "newURL" | "url" | "inputType" | "pointerType"
                | "oldState" | "newState" | "blockedURI" | "documentURI" | "effectiveDirective" | "originalPolicy"
                | "referrer" | "sample" | "sourceFile" | "violatedDirective" => {
                let s = if raw.is_undefined() { String::new() } else { cx.to_string(raw)?.to_string() };
                cx.vm.new_string(&s)
            }
            _ => raw,
        };
        if class == "SecurityPolicyViolationEvent" {
            with_host(cx, |vm, h| { crate::csp::set_event_attribute(vm, h, obj, key, v); Ok(()) })?;
        } else {
            field(cx.vm, obj, key, v);
        }
    }
    Ok(())
}

/// `TransitionEventInit` / `AnimationEventInit`, members read in name order.
fn init_motion_fields(cx: &mut JsContext, obj: ObjId, class: &str, init: JsValue) -> JsResult<()> {
    let text = |cx: &mut JsContext, key: &str| -> JsResult<String> {
        let raw = member(cx, init, key)?;
        Ok(if raw.is_undefined() { String::new() } else { cx.to_string(raw)?.to_string() })
    };
    let raw = member(cx, init, "animation")?;
    let animation = if raw.is_nullish() { JsValue::NULL }
        else if raw.is_object() { raw }
        else { return Err(cx.vm.type_error("animation must be an Animation")) };
    let animation_name = if class == "AnimationEvent" { Some(text(cx, "animationName")?) } else { None };
    let raw = member(cx, init, "elapsedTime")?;
    let elapsed_time = if raw.is_undefined() { 0. } else { cx.to_number(raw)? };
    if !elapsed_time.is_finite() { return Err(cx.vm.type_error("elapsedTime must be finite")); }
    let name = match animation_name { Some(n) => n, None => text(cx, "propertyName")? };
    let pseudo_element = text(cx, "pseudoElement")?;
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, JsValue::from_obj(obj), HostClass::Event)?;
    h.live_events.get_mut(&id).unwrap().motion =
        Some(Box::new(MotionFields { name, elapsed_time, pseudo_element, animation, animation_id: None }));
    Ok(())
}

/// WebIDL `unsigned short`: the integer part of `n`, modulo 2^16.
fn to_uint16(n: f64) -> u16 {
    if n.is_finite() { n.trunc().rem_euclid(65536.) as u16 } else { 0 }
}

fn message_fields<'a>(vm: &mut Vm, h: &'a WebHost, t: JsValue) -> JsResult<&'a MessageFields> {
    let id = h.receiver_id(vm, t, HostClass::Event)?;
    h.live_events[&id].message.as_deref().ok_or_else(|| vm.type_error("Expected a MessageEvent"))
}

pub(crate) fn message_data(cx: &mut JsContext, event: JsValue) -> JsResult<JsValue> {
    with_host(cx, |vm, h| Ok(message_fields(vm, h, event)?.data))
}

fn dom_string_or_empty(cx: &mut JsContext, v: JsValue) -> JsResult<JsValue> {
    if v.is_undefined() { Ok(cx.vm.new_string("")) } else { cx.to_string_value(v) }
}

fn usv_string_or_empty(cx: &mut JsContext, v: JsValue) -> JsResult<JsValue> {
    if v.is_undefined() { return Ok(cx.vm.new_string("")); }
    let origin = cx.to_string(v)?;
    Ok(cx.vm.new_string(&origin))
}

fn message_source(cx: &mut JsContext, v: JsValue) -> JsResult<JsValue> {
    if v.is_nullish() { return Ok(JsValue::NULL); }
    if crate::messaging_js::port_of(cx, v)?.is_some() { return Ok(v); }
    let (vm, h) = host_parts(cx)?;
    let window = h.config.worker_scope.is_none() && v.as_obj().is_some_and(|obj|
        crate::frame_proxy::resolve_window_ctx(vm, h, v).is_some() || h.frames.remote_parent == Some(obj)
            || h.frames.popup_proxies.values().any(|proxy| proxy.object == obj));
    if window || crate::sw_js::is_service_worker(vm, h, v) { return Ok(v); }
    Err(vm.type_error("Expected a WindowProxy, MessagePort or ServiceWorker"))
}

fn message_ports(cx: &mut JsContext, raw: JsValue, realm: makepad_js::RealmId) -> JsResult<JsValue> {
    let ports = if raw.is_undefined() { Vec::new() } else {
        cx.root(raw);
        cx.iterable_to_list_checked(raw, |cx, port| {
            if crate::messaging_js::port_of(cx, port)?.is_none() {
                return Err(cx.vm.type_error("Expected a MessagePort"));
            }
            Ok(())
        })?.ok_or_else(|| cx.vm.type_error("ports must be a sequence"))?
    };
    Ok(cx.vm.in_realm(realm, |vm| crate::messaging_js::frozen_ports(vm, &ports)))
}

fn init_message_event(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let realm = with_host(cx, |vm, h| Ok(message_fields(vm, h, t)?.realm))?;
    let init = LegacyEventInit::parse(cx, a)?;
    let data = arg_or_null(a, 3);
    let origin = usv_string_or_empty(cx, arg(a, 4))?;
    cx.root(origin);
    let last_event_id = dom_string_or_empty(cx, arg(a, 5))?;
    cx.root(last_event_id);
    let source = message_source(cx, arg(a, 6))?;
    let ports = message_ports(cx, arg(a, 7), realm)?;
    init.apply(cx, t, |_, _, live| {
        *live.message.as_deref_mut().unwrap() = MessageFields { data, origin, last_event_id, source, ports, realm };
    })
}

/// Reads one attribute of a `CloseEvent`.
fn close_attr(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::Event)?;
    let Some(close) = h.live_events[&id].close.as_deref() else {
        return Err(vm.type_error("Illegal invocation"));
    };
    Ok(match key {
        "wasClean" => JsValue::from_bool(close.was_clean),
        "code" => JsValue::from_i32(i32::from(close.code)),
        _ => vm.new_string(&close.reason),
    })
}

/// Reads one attribute of a transition or animation event.
fn motion_attr(cx: &mut JsContext, t: JsValue, class: &str, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::Event)?;
    let Some(motion) = h.live_events[&id].motion.as_deref() else {
        return Err(vm.type_error("Illegal invocation"));
    };
    Ok(match key {
        "name" => vm.new_string(&motion.name),
        "elapsedTime" => JsValue::number(motion.elapsed_time),
        "pseudoElement" => vm.new_string(&motion.pseudo_element),
        _ => match motion.animation_id.filter(|_| motion.animation.is_nullish()) {
            Some(anim) => {
                let kind = if class == "TransitionEvent" { AnimKind::CssTransition } else { AnimKind::CssAnimation };
                let wrapped = crate::web_anim_js::wrap_animation(vm, h, anim, kind);
                if let Some(m) = h.live_events.get_mut(&id).unwrap().motion.as_mut() { m.animation = wrapped; }
                wrapped
            }
            None => motion.animation,
        },
    })
}

pub(crate) fn install_window_event_accessor(vm: &mut Vm, win: ObjId) {
    accessor(
        vm,
        win,
        "event",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let (_, window) = crate::frame_proxy::require_same_origin_window(vm, h, t)?;
            Ok(h.events.current_events.get(&window).copied().unwrap_or(JsValue::UNDEFINED))
        })),
        Some(|cx, t, a| {
            let window = crate::window_attributes::receiver(cx, t, true)?;
            let key = cx.vm.atoms.intern("event");
            cx.create_data_property_or_throw(window, key, arg(a, 0))?;
            Ok(JsValue::UNDEFINED)
        }),
    );
}

/// CSSOM View §10 `MouseEvent.prototype.{offsetX, offsetY}`: coordinates relative
/// to the padding edge of `event.target` while dispatching, else `pageX`/`pageY`.
fn mouse_offset_coord(cx: &mut JsContext, t: JsValue, is_x: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let eid = h.receiver_id(vm, t, HostClass::Event)?;
    let Some(ev_obj) = t.as_obj() else { return Ok(JsValue::number(0.0)) };
    let client = crate::js_host::own(vm, ev_obj, if is_x { "clientX" } else { "clientY" })
        .as_number()
        .unwrap_or(0.0);
    let live = &h.live_events[&eid];
    if live.dispatching {
        if let Some(n) = h.try_id(vm, live.target, HostClass::Node).map(crate::shadow_js::node_id) {
            if h.page.dom.element_data(n).is_some() {
                h.ensure_layout_for_js();
                if let Some(idx) = h.paint_tree.index_of(crate::tree_build::layout_id(n)) {
                    let pb = h.paint_tree.nodes[idx].padding_box;
                    let mapped = crate::observers_js::mapped_rect(&h.paint_tree, idx, pb);
                    let edge = f64::from(if is_x { mapped.x } else { mapped.y });
                    return Ok(JsValue::number(client - edge));
                }
            }
        }
    }
    Ok(JsValue::number(page_coord(vm, h, ev_obj, is_x)))
}

/// `pageX`/`pageY`: the value the event was made with by user input, else the client
/// coordinate plus the current scroll offset (CSSOM View §10).
fn page_coord(vm: &mut Vm, h: &WebHost, ev_obj: ObjId, is_x: bool) -> f64 {
    if let Some(page) = crate::js_host::own(vm, ev_obj, if is_x { "pageX" } else { "pageY" }).as_number() {
        return page;
    }
    let client = crate::js_host::own(vm, ev_obj, if is_x { "clientX" } else { "clientY" }).as_number().unwrap_or(0.0);
    let scroll = h.frames.active_frame.and_then(|f| h.frames.by_iframe.get(&f))
        .map_or(h.paint_tree.viewport_scroll, |f| f.render.scroll);
    client + f64::from(if is_x { scroll.x } else { scroll.y })
}

fn mouse_page_coord(cx: &mut JsContext, t: JsValue, is_x: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    h.receiver_id(vm, t, HostClass::Event)?;
    let Some(ev_obj) = t.as_obj() else { return Ok(JsValue::number(0.0)) };
    Ok(JsValue::number(page_coord(vm, h, ev_obj, is_x)))
}

fn event_number(cx: &mut JsContext, a: &[JsValue], index: usize) -> JsResult<JsValue> {
    let v = arg(a, index);
    let value = if v.is_undefined() { 0 } else { cx.to_int32(v)? };
    Ok(JsValue::number(f64::from(value)))
}

fn set_modifiers(vm: &mut Vm, obj: ObjId, a: &[JsValue], start: usize) {
    for (i, name) in ["ctrlKey", "altKey", "shiftKey", "metaKey"].into_iter().enumerate() {
        field(vm, obj, name, JsValue::from_bool(vm.truthy(arg(a, start + i))));
    }
}

fn exception_attr(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::Event)?;
    match h.live_events[&id].exception.as_deref() {
        Some(&ExceptionFields::Error { message, filename, lineno, colno, error }) => match key {
            "message" => Ok(message),
            "filename" => Ok(filename),
            "lineno" => Ok(JsValue::number(lineno as f64)),
            "colno" => Ok(JsValue::number(colno as f64)),
            "error" => Ok(error),
            _ => Err(vm.type_error("Expected PromiseRejectionEvent")),
        },
        Some(&ExceptionFields::Rejection { promise, reason }) => match key {
            "promise" => Ok(promise),
            "reason" => Ok(reason),
            _ => Err(vm.type_error("Expected ErrorEvent")),
        },
        None => Err(vm.type_error("Illegal invocation")),
    }
}

pub(crate) fn install_extra(vm: &mut Vm, h: &WebHost) {
    macro_rules! exception_attributes {
        ($class:literal, $($name:literal),+) => {{
            let proto = h.bootstrap_root_proto($class);
            $(accessor(vm, proto, $name, Some(|cx, t, _| exception_attr(cx, t, $name)), None);)+
        }};
    }
    exception_attributes!("ErrorEvent", "message", "filename", "lineno", "colno", "error");
    exception_attributes!("PromiseRejectionEvent", "promise", "reason");
    let transition = h.bootstrap_root_proto("TransitionEvent");
    accessor(vm, transition, "propertyName", Some(|cx, t, _| motion_attr(cx, t, "TransitionEvent", "name")), None);
    accessor(vm, transition, "elapsedTime", Some(|cx, t, _| motion_attr(cx, t, "TransitionEvent", "elapsedTime")), None);
    accessor(vm, transition, "pseudoElement", Some(|cx, t, _| motion_attr(cx, t, "TransitionEvent", "pseudoElement")), None);
    accessor(vm, transition, "animation", Some(|cx, t, _| motion_attr(cx, t, "TransitionEvent", "animation")), None);
    let animation = h.bootstrap_root_proto("AnimationEvent");
    accessor(vm, animation, "animationName", Some(|cx, t, _| motion_attr(cx, t, "AnimationEvent", "name")), None);
    accessor(vm, animation, "elapsedTime", Some(|cx, t, _| motion_attr(cx, t, "AnimationEvent", "elapsedTime")), None);
    accessor(vm, animation, "pseudoElement", Some(|cx, t, _| motion_attr(cx, t, "AnimationEvent", "pseudoElement")), None);
    accessor(vm, animation, "animation", Some(|cx, t, _| motion_attr(cx, t, "AnimationEvent", "animation")), None);
    let close = h.bootstrap_root_proto("CloseEvent");
    accessor(vm, close, "wasClean", Some(|cx, t, _| close_attr(cx, t, "wasClean")), None);
    accessor(vm, close, "code", Some(|cx, t, _| close_attr(cx, t, "code")), None);
    accessor(vm, close, "reason", Some(|cx, t, _| close_attr(cx, t, "reason")), None);
    let message = h.bootstrap_root_proto("MessageEvent");
    macro_rules! message_attributes {
        ($($name:literal => $slot:ident),+) => {
            $(accessor(vm, message, $name, Some(|cx, t, _| with_host(cx, |vm, h| Ok(message_fields(vm, h, t)?.$slot))), None);)+
        };
    }
    message_attributes!("data" => data, "origin" => origin, "lastEventId" => last_event_id, "source" => source, "ports" => ports);
    method(vm, message, "initMessageEvent", 1, init_message_event);
    install_window_event_accessor(vm, vm.global);
    method(vm, vm.global, "reportError", 1, report_error_call);
    let mouse = h.bootstrap_root_proto("MouseEvent");
    accessor(vm, mouse, "offsetX", Some(|cx, t, _| mouse_offset_coord(cx, t, true)), None);
    accessor(vm, mouse, "offsetY", Some(|cx, t, _| mouse_offset_coord(cx, t, false)), None);
    accessor(vm, mouse, "pageX", Some(|cx, t, _| mouse_page_coord(cx, t, true)), None);
    accessor(vm, mouse, "pageY", Some(|cx, t, _| mouse_page_coord(cx, t, false)), None);
    // `x`/`y` are `clientX`/`clientY` under another name.
    accessor(vm, mouse, "x", Some(|cx, t, _| { with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::Event))?; crate::js_host::prop(cx, t, "clientX") }), None);
    accessor(vm, mouse, "y", Some(|cx, t, _| { with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::Event))?; crate::js_host::prop(cx, t, "clientY") }), None);

    let kb = h.bootstrap_root_proto("KeyboardEvent");
    method(vm, kb, "initKeyboardEvent", 1, |cx, t, a| {
        let init = LegacyEventInit::parse(cx, a)?;
        let key = if arg(a, 4).is_undefined() { None } else { Some(cx.to_string(a[4])?) };
        let location = if arg(a, 5).is_undefined() { 0 } else { cx.to_uint32(a[5])? };
        init.apply(cx, t, |vm, obj, _| {
            field(vm, obj, "view", arg_or_null(a, 3));
            let key = vm.new_string(key.as_deref().unwrap_or(""));
            field(vm, obj, "key", key);
            field(vm, obj, "location", JsValue::number(f64::from(location)));
            set_modifiers(vm, obj, a, 6);
        })
    });
    let ui = h.bootstrap_root_proto("UIEvent");
    method(vm, ui, "initUIEvent", 1, |cx, t, a| {
        let init = LegacyEventInit::parse(cx, a)?;
        let detail = event_number(cx, a, 4)?;
        init.apply(cx, t, |vm, obj, live| {
            live.detail = detail;
            field(vm, obj, "view", arg_or_null(a, 3));
        })
    });
    method(vm, mouse, "initMouseEvent", 1, |cx, t, a| {
        let init = LegacyEventInit::parse(cx, a)?;
        let detail = event_number(cx, a, 4)?;
        let mut coords = [JsValue::UNDEFINED; 4];
        for (i, coord) in coords.iter_mut().enumerate() {
            *coord = event_number(cx, a, 5 + i)?;
        }
        let button = event_number(cx, a, 13)?;
        init.apply(cx, t, |vm, obj, live| {
            live.detail = detail;
            field(vm, obj, "view", arg_or_null(a, 3));
            for (name, value) in ["screenX", "screenY", "clientX", "clientY"].into_iter().zip(coords) {
                field(vm, obj, name, value);
            }
            set_modifiers(vm, obj, a, 9);
            field(vm, obj, "button", button);
            field(vm, obj, "relatedTarget", arg_or_null(a, 14));
        })
    });
    let bu = h.bootstrap_root_proto("BeforeUnloadEvent");
    let rv = vm.new_string("");
    let k = vm.atoms.intern("returnValue");
    vm.define_value(bu, k, rv, PropFlags::DEFAULT);
    let pe = h.bootstrap_root_proto("ProgressEvent");
    accessor(vm, pe, "lengthComputable", Some(|cx, t, _| progress_field(cx, t, 0)), None);
    accessor(vm, pe, "loaded", Some(|cx, t, _| progress_field(cx, t, 1)), None);
    accessor(vm, pe, "total", Some(|cx, t, _| progress_field(cx, t, 2)), None);
}

fn progress_field(cx: &mut JsContext, t: JsValue, idx: u8) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::Event)?;
    let Some((lc, loaded, total)) = h.live_events.get(&id).and_then(|e| e.progress) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    Ok(match idx {
        0 => JsValue::from_bool(lc),
        1 => JsValue::number(loaded),
        _ => JsValue::number(total),
    })
}

pub(crate) fn legacy_event_type(ty: &str) -> Option<&'static str> {
    match ty {
        "transitionend" => Some("webkitTransitionEnd"),
        "animationstart" => Some("webkitAnimationStart"),
        "animationiteration" => Some("webkitAnimationIteration"),
        "animationend" => Some("webkitAnimationEnd"),
        "wheel" => Some("mousewheel"),
        _ => None,
    }
}

/// Web IDL callbacks report uncaught exceptions on the callback's global.
/// The scheduler, the receiver and the thrown object may each be in another realm.
pub(crate) fn call_and_report(cx: &mut JsContext, callback: JsValue, this: JsValue, args: &[JsValue]) -> JsResult<()> {
    let (frame, window) = with_host(cx, |vm, h| {
        let realm = callback.as_obj().and_then(|o| crate::frames_nav::callback_realm(vm, h, o));
        Ok((realm.and_then(|(doc, _)| h.frames.frame_of_doc(doc)), realm.map_or_else(|| h.frames.root_global_or(vm), |(_, w)| w)))
    })?;
    crate::frames::with_frame(cx, Some(frame), |cx| {
        match cx.call(callback, this, args) {
            Err(JsException::Thrown(e)) => report_listener_exception(cx, Some(window), e),
            result => result.map(|_| ()),
        }
    })
}

/// HTML "report an exception": dispatches a cancelable `ErrorEvent("error")`
/// on the target window; logs via `report_throw` if uncanceled.
pub(crate) fn report_listener_exception(cx: &mut JsContext, target_win: Option<ObjId>, err: JsValue) -> JsResult<()> {
    report_exception_on(cx, target_win, err, "", 0, 0)
}

pub(crate) fn report_exception_at(cx: &mut JsContext, err: JsValue, filename: &str, lineno: u32, colno: u32) -> JsResult<()> {
    report_exception_on(cx, None, err, filename, lineno, colno)
}

/// `reportError(e)`: reports `e` as an uncaught exception at the place its stack names.
fn report_error_call(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let window = crate::window_attributes::receiver(cx, t, true)?;
    crate::dom_bindings::require_args(cx, a, 1)?;
    let stack = if a[0].is_object() { crate::js_host::prop(cx, a[0], "stack")? } else { JsValue::UNDEFINED };
    // A value without a stack is placed where it is reported.
    let stack = if stack.as_str_id().is_some() { cx.to_string(stack)?.to_string() } else { cx.vm.capture_stack() };
    let (file, line, column) = first_script_frame(&stack).unwrap_or_default();
    report_exception_on(cx, Some(window), a[0], &file, line, column)?;
    Ok(JsValue::UNDEFINED)
}

// The first frame (`name@file:line:column`, or `at name (file:line)`) places it.
// Frames of the engine's own script preludes are not the page's.
fn first_script_frame(stack: &str) -> Option<(String, u32, u32)> {
    stack.lines().map(str::trim).filter(|text| !text.contains("Prelude:")).find_map(|text| {
        let file = if let Some(frame) = text.strip_prefix("at ") {
            frame.split_once(" (").map_or(frame, |(_, file)| file.trim_end_matches(')'))
        } else { text.split_once('@')?.1 };
        let (head, last) = file.rsplit_once(':')?;
        let last: u32 = last.parse().ok()?;
        let (file, line, column) = match head.rsplit_once(':') {
            Some((file, line)) if line.parse::<u32>().is_ok() => (file, line.parse().ok()?, last),
            _ => (head, last, 1),
        };
        Some((file.to_string(), line, column))
    })
}

pub(crate) fn report_exception_on(
    cx: &mut JsContext,
    target_win: Option<ObjId>,
    err: JsValue,
    filename: &str,
    lineno: u32,
    colno: u32,
) -> JsResult<()> {
    cx.with_temp_roots(|cx| {
        cx.root(err);
        let worker = with_host(cx, |_, h| {
            h.events.exceptions_reported += 1;
            Ok(h.config.worker_scope.clone())
        })?;
        // Read the engine's own trace without invoking a user-supplied stack getter.
        let location = if worker.is_some() || filename.is_empty() {
            let frame = err.as_obj().and_then(|o| cx.vm.error_stack(o)).and_then(|s| s.as_str_id())
                .and_then(|id| first_script_frame(cx.vm.heap.str(id)))
                .filter(|(file, _, _)| !file.starts_with('<'));
            if frame.is_none() && filename.is_empty() {
                let url = with_host(cx, |_, h| {
                    let owner = target_win.map_or(h.frames.active_frame, |win| h.frames.by_window.get(&win).copied());
                    let doc = crate::frame_proxy::context_doc(h, owner).unwrap_or(h.page.doc);
                    Ok(h.document_url(doc).to_string())
                })?;
                Some((url, lineno, colno))
            } else { frame }
        } else { None };
        let (filename, lineno, colno) = location.as_ref().map_or((filename, lineno, colno), |(f, l, c)| (f.as_str(), *l, *c));
        let message = crate::js_host::format_value(cx, err).unwrap_or_else(|_| "Uncaught exception".into());
        if dispatch_error(cx, target_win, &message, err, filename, lineno, colno)? {
            if let Some(scope) = worker.filter(|s| s.kind == crate::worker_js::WorkerKind::Dedicated) {
                scope.link.send_to_main(crate::worker_wire::WorkerToMain::Error { message, filename: filename.to_owned(), lineno, colno });
            } else {
                crate::js_host::report_throw(cx, err)?;
            }
        }
        Ok(())
    })
}

/// A browser-generated ErrorEvent carries a message and a null error value.
pub(crate) fn report_error_message(cx: &mut JsContext, message: &str) -> JsResult<()> {
    if dispatch_error(cx, None, message, JsValue::NULL, "", 0, 0)? {
        with_host(cx, |_, h| { h.console(3, message.to_owned()); Ok(()) })?;
    }
    Ok(())
}

pub(crate) fn dispatch_error(
    cx: &mut JsContext,
    target_win: Option<ObjId>,
    message: &str,
    err: JsValue,
    filename: &str,
    lineno: u32,
    colno: u32,
) -> JsResult<bool> {
    let win_id = with_host(cx, |vm, h| {
        Ok(target_win.unwrap_or_else(|| {
            h.frames.active_frame
                .and_then(|f| h.frames.by_iframe.get(&f).and_then(|st| st.window()))
                .unwrap_or_else(|| h.frames.root_global_or(vm))
        }))
    })?;
    let already = with_host(cx, |_, h| Ok(h.events.reporting_error.contains(&win_id)))?;
    if already { return Ok(true); }
    let setup = with_host(cx, |vm, h| {
        h.events.reporting_error.insert(win_id);
        let mut live = LiveEvent::new("error", false, true, JsValue::NULL);
        live.exception = Some(Box::new(ExceptionFields::Error {
            message: vm.new_string(message), filename: vm.new_string(filename), lineno, colno, error: err,
        }));
        let (_, ev) = h.new_event(vm, "ErrorEvent", live);
        Ok((JsValue::from_obj(win_id), ev))
    });
    let res = setup.and_then(|(win, ev)| dispatch(cx, win, ev));
    let _ = with_host(cx, |_, h| { h.events.reporting_error.remove(&win_id); Ok(()) });
    res
}

pub(crate) fn is_default_passive_target(h: &WebHost, kind: &str, target_node: Option<NodeId>) -> bool {
    if !matches!(kind, "touchstart" | "touchmove" | "wheel" | "mousewheel") {
        return false;
    }
    let Some(n) = target_node else { return true }; // Window
    let dom = &h.page.dom;
    if dom.node(n).is_some_and(|nd| nd.is_document()) { return true; }
    let doc = h.owner_document(n);
    if dom.document_element(doc) == Some(n) { return true; }
    dom.document_element(doc).is_some_and(|html| {
        dom.children(html).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html("body") || e.is_html("frameset"))) == Some(n)
    })
}

/// Retargets a node inside shadow trees out to the outermost light-DOM host
/// when the dispatch target is a non-Node `EventTarget` (e.g. `Window` / `XHR`).
pub(crate) fn retarget_to_light(dom: &Dom, mut a: NodeId) -> NodeId {
    while let Some(host) = dom.shadow_host(dom.subtree_root(a)) {
        a = host;
    }
    a
}

// ----- WHATWG DOM §2.9 Activation Behavior -----

pub(crate) enum ActivationPlan {
    Checkbox { node: NodeId, prev_checked: Option<bool> },
    Radio { node: NodeId, prev_self: Option<bool>, prev_group: Vec<(NodeId, Option<bool>)>, was_checked: bool },
    Link { node: NodeId, href: String },
    Submit { node: NodeId, form: NodeId, image_xy: Option<(i32, i32)> },
    Reset { form: NodeId },
    Summary { details: NodeId },
    Label { control: NodeId },
}

fn is_interactive_content(e: &ElementData) -> bool {
    if e.ns != Namespace::Html { return false; }
    match e.tag.as_str() {
        "button" | "details" | "embed" | "iframe" | "label" | "select" | "textarea" => true,
        "a" => e.attr("href").is_some(),
        "input" => !input_type(e).eq_ignore_ascii_case("hidden"),
        "audio" | "video" => e.attr("controls").is_some(),
        "img" | "object" => e.attr("usemap").is_some(),
        _ => false,
    }
}

fn first_summary_of_details(dom: &Dom, node: NodeId) -> Option<NodeId> {
    if !dom.element_data(node).is_some_and(|e| e.is_html("summary")) { return None; }
    let parent = dom.parent(node)?;
    if !dom.element_data(parent).is_some_and(|e| e.is_html("details")) { return None; }
    let first = dom.children(parent).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html("summary")));
    (first == Some(node)).then_some(parent)
}

pub(crate) fn find_and_pre_activate(h: &mut WebHost, path: &[EventPathStep], bubbles: bool, click_xy: (f64, f64)) -> Option<ActivationPlan> {
    let limit = if bubbles { path.len() } else { path.len().min(1) };
    let mut saw_interactive = false;
    let doc = h.page.doc;
    let mut found = None;
    for step in &path[..limit] {
        let node = step.node;
        let dom = &h.page.dom;
        let Some(e) = dom.element_data(node) else { continue };
        let kind = if e.is_html("input") { input_type(e) } else { String::new() };
        let disabled = is_disabled(dom, node);
        if kind == "checkbox" {
            let prev_checked = e.form.as_ref().and_then(|f| f.checked);
            found = Some(ActivationPlan::Checkbox { node, prev_checked });
            break;
        }
        if kind == "radio" {
            let was_checked = is_checked(e);
            let prev_self = e.form.as_ref().and_then(|f| f.checked);
            let prev_group = radio_group_snapshot(dom, doc, node);
            found = Some(ActivationPlan::Radio { node, prev_self, prev_group, was_checked });
            break;
        }
        if is_link(e) {
            if let Some(href) = e.attr("href") {
                found = Some(ActivationPlan::Link { node, href: href.to_owned() });
                break;
            }
        }
        let is_reset = kind == "reset"
            || (e.is_html("button") && e.attr("type").is_some_and(|t| t.trim().eq_ignore_ascii_case("reset")));
        if is_submit_button(e) && !disabled {
            if let Some(form) = form_owner(dom, h.owner_document(node), node) {
                let image_xy = if kind == "image" {
                    h.ensure_layout_for_js();
                    let rect = crate::elem_bindings::client_bounds(&h.paint_tree, &h.page.dom, node);
                    let x = (click_xy.0 - f64::from(rect.x)).round().max(0.0) as i32;
                    let y = (click_xy.1 - f64::from(rect.y)).round().max(0.0) as i32;
                    Some((x, y))
                } else {
                    None
                };
                found = Some(ActivationPlan::Submit { node, form, image_xy });
                break;
            }
        }
        if is_reset && !disabled {
            if let Some(form) = form_owner(dom, h.owner_document(node), node) {
                found = Some(ActivationPlan::Reset { form });
                break;
            }
        }
        if let Some(details) = first_summary_of_details(dom, node) {
            found = Some(ActivationPlan::Summary { details });
            break;
        }
        if e.is_html("label") {
            if !saw_interactive {
                if let Some(control) = labelled_control(dom, h.owner_document(node), node) {
                    if !path.iter().any(|s| s.node == control) {
                        found = Some(ActivationPlan::Label { control });
                    }
                }
            }
            break;
        }
        if is_interactive_content(e) {
            saw_interactive = true;
        }
    }
    match &found {
        Some(ActivationPlan::Checkbox { node, .. }) => {
            let was = h.page.dom.element_data(*node).is_some_and(is_checked);
            set_checked(h, *node, Some(!was));
        }
        Some(ActivationPlan::Radio { node, .. }) => {
            pick_radio(h, *node);
        }
        _ => {}
    }
    found
}

fn radio_group_snapshot(dom: &Dom, doc: NodeId, radio: NodeId) -> Vec<(NodeId, Option<bool>)> {
    let Some(name) = dom.get_attr(radio, "name").filter(|n| !n.is_empty()) else { return Vec::new() };
    let owner = form_owner(dom, doc, radio);
    let root = crate::js_host::arena_root(dom, radio);
    dom.descendants(root).filter(|&n| {
        n != radio
            && dom.element_data(n).is_some_and(|e| e.is_html("input") && input_type(e) == "radio")
            && dom.get_attr(n, "name") == Some(name)
            && form_owner(dom, doc, n) == owner
    }).map(|n| (n, dom.element_data(n).and_then(|e| e.form.as_ref().and_then(|f| f.checked)))).collect()
}

pub(crate) fn cancel_activation(h: &mut WebHost, plan: ActivationPlan) {
    match plan {
        ActivationPlan::Checkbox { node, prev_checked, .. } => {
            set_checked(h, node, prev_checked);
        }
        ActivationPlan::Radio { node, prev_self, prev_group, .. } => {
            set_checked(h, node, prev_self);
            for (other, prev) in prev_group {
                set_checked(h, other, prev);
            }
        }
        _ => {}
    }
}

/// A script-clicked link that goes elsewhere: it replaces what its browsing
/// context was asked before it in this turn. A `javascript:` URL aimed at a frame
/// runs as soon as the turn ends, ahead of the page's `load`.
fn plan_link_navigation(h: &mut WebHost, node: NodeId, javascript: bool) {
    let target = h.page.dom.get_attr(node, "target").unwrap_or("").to_owned();
    let doc = h.owner_document(node);
    let dom = &h.page.dom;
    let url = Url::parse_with_base(dom.get_attr(node, "href").unwrap_or(""), &h.document_base(doc)).ok();
    // A `javascript:` URL that yields nothing, or a fragment, leaves an earlier submission standing.
    if url.as_ref().is_some_and(|u| u.scheme() != "javascript" && u.fragment().is_none()) {
        h.page.pending_form_submits.retain(|s| dom.get_attr(s.form, "target").unwrap_or("") != target);
    }
    let frame = h.frames.by_iframe.iter()
        .filter(|(&id, f)| f.active && !target.is_empty() && f.name == target && h.is_in_active_doc(id))
        .map(|(&id, _)| id).min_by_key(|id| id.0.get());
    if let Some(frame) = frame {
        // The earlier `javascript:` navigation of that frame has not run yet.
        h.actions.retain(|a| !matches!(a, HostAction::FrameNavigateUrl { iframe, url, .. } if *iframe == frame && url.scheme() == "javascript"));
        let source = h.frames.frame_of_doc(doc);
        if javascript && source != Some(frame) && crate::frame_proxy::contexts_same_origin_domain(h, source, Some(frame)) {
            if let Some(url) = url {
                h.actions.push(HostAction::FrameNavigateUrl { iframe: frame, source: doc, url });
                return;
            }
        }
        if let Some(asked) = h.frames.by_iframe.get_mut(&frame) { asked.nav_source = Some(doc); }
    }
    h.page.pending_link_clicks.push(node);
}

pub(crate) fn post_activate(cx: &mut JsContext, plan: ActivationPlan) -> JsResult<()> {
    match plan {
        ActivationPlan::Checkbox { node, .. } => {
            let connected = with_host(cx, |_, h| Ok(h.page.dom.is_connected(h.owner_document(node), node)))?;
            if connected {
                crate::platform_js::fire_simple(cx, node, "input", false)?;
                crate::platform_js::fire_simple(cx, node, "change", false)?;
            }
        }
        ActivationPlan::Radio { node, was_checked, .. } => {
            let connected = with_host(cx, |_, h| Ok(h.page.dom.is_connected(h.owner_document(node), node)))?;
            if connected && !was_checked {
                crate::platform_js::fire_simple(cx, node, "input", false)?;
                crate::platform_js::fire_simple(cx, node, "change", false)?;
            }
        }
        ActivationPlan::Link { node, href } => {
            let trimmed = href.trim();
            // The parsed URL tells a `javascript:` link; one that fails to parse goes nowhere.
            let parsed = with_host(cx, |_, h| Ok(Url::parse_with_base(trimmed, &h.document_base(h.owner_document(node))).ok()))?;
            let script = parsed.as_ref().filter(|u| u.scheme() == "javascript");
            // One aimed elsewhere runs in that browsing context, as any targeted link is followed.
            let targeted = script.is_some() && with_host(cx, |_, h| Ok(h.page.dom.get_attr(node, "target")
                .is_some_and(|t| !t.is_empty() && !t.eq_ignore_ascii_case("_self"))))?;
            if let Some(url) = script.filter(|_| !targeted) {
                // It runs in a task of the link's own document, as the URL was when clicked.
                let url = url.clone();
                with_host(cx, |_, h| {
                    let source = h.owner_document(node);
                    let action = match h.frames.frame_of_doc(source) {
                        Some(iframe) => HostAction::FrameNavigateUrl { iframe, source, url },
                        None => HostAction::LocationNavigate { url, replace: false, user_activated: false },
                    };
                    h.actions.push(action);
                    Ok(())
                })?;
            } else if targeted || with_host(cx, |_, h| Ok(crate::interaction::link_leaves_place(h, node)))? {
                with_host(cx, |_, h| { plan_link_navigation(h, node, script.is_some()); Ok(()) })?;
            } else if let Some(url) = parsed {
                if !crate::web_apis::follow_fragment_link(cx, &url)? {
                    with_host(cx, |_, h| { h.actions.push(HostAction::LocationNavigate { url, replace: false, user_activated: h.has_user_activation() }); Ok(()) })?;
                }
            }
        }
        ActivationPlan::Submit { node, form, image_xy } => {
            let ok = with_host(cx, |_, h| {
                let doc = h.owner_document(form);
                let ok = !is_disabled(&h.page.dom, node) && h.page.dom.is_connected(doc, form);
                if ok {
                    if let Some(xy) = image_xy {
                        h.attrs.image_submit_coords.insert(node, xy);
                    }
                }
                Ok(ok)
            })?;
            if ok && with_host(cx, |_, h| Ok(crate::interaction::has_control_closed_by_eof(&h.page.dom, form)))? {
                crate::platform_js::fire_simple(cx, form, "error", false)?;
            } else if ok {
                let res = crate::platform_js::submit(cx, form, Some(node), true);
                if image_xy.is_some() {
                    let _ = with_host(cx, |_, h| { h.attrs.image_submit_coords.remove(&node); Ok(()) });
                }
                res?;
            }
        }
        ActivationPlan::Reset { form } => {
            let ok = with_host(cx, |_, h| {
                let doc = h.owner_document(form);
                Ok(h.page.dom.is_connected(doc, form))
            })?;
            if ok { crate::platform_js::reset_with_event(cx, form)?; }
        }
        ActivationPlan::Summary { details } => {
            with_host(cx, |_, h| {
                let was_open = h.page.dom.has_attr(details, "open");
                crate::custom_elements_js::set_attr(h, details, "open", (!was_open).then_some(""));
                crate::elem_bindings::changed(h, details, "open");
                Ok(())
            })?;
        }
        ActivationPlan::Label { control } => {
            let target = with_host(cx, |vm, h| Ok(h.wrap_node(vm, control)))?;
            crate::platform_js::click(cx, target, &[])?;
        }
    }
    Ok(())
}

pub(crate) use makepad_web_net::url::percent_decode;

#[derive(Default)]
pub(crate) struct EventInit<'a> {
    pub related_target: Option<NodeId>,
    pub state: Option<Option<&'a str>>,
    pub strings: &'a [(&'a str, &'a str)],
    pub numbers: &'a [(&'a str, f64)],
    pub flags: &'a [(&'a str, bool)],
    /// The event crosses shadow boundaries.
    pub composed: bool,
    /// The attributes of a transition or animation event.
    pub motion: Option<MotionFields>,
    /// The pseudo-element of the target that the event is about.
    pub pseudo: Option<crate::pseudo_element_js::PseudoKind>,
    /// A snap event's `snapTargetBlock` and `snapTargetInline`.
    pub snap_targets: Option<[Option<NodeId>; 2]>,
}

/// What `PageSession::fire_at` dispatches an event at.
#[derive(Clone, Copy)]
pub(crate) enum FireTarget {
    Window,
    Node(NodeId),
    /// The canvas element or the OffscreenCanvas that owns its context.
    Canvas(NodeId),
    /// Any `EventTarget` object the caller keeps alive.
    #[cfg(feature = "webgl")]
    Object(JsValue),
}

/// Tasks on the HTML DOM manipulation task source. The promise and reason
/// stay rooted until the event runs, even across a parser pause.
pub(crate) enum DomTask {
    ScriptError(NodeId),
    Toggle(NodeId, bool),
    Rejection { promise: ObjId, reason: JsValue, handled: bool },
}

impl DomTask {
    pub(crate) fn node(&self) -> Option<NodeId> {
        match *self {
            Self::ScriptError(node) | Self::Toggle(node, _) => Some(node),
            Self::Rejection { .. } => None,
        }
    }
}

impl WebHost {
    pub(crate) fn queue_handled(&mut self, vm: &mut Vm) {
        for (promise, reason) in vm.take_handled_rejections() {
            self.page.dom_tasks.push_back(DomTask::Rejection { promise, reason, handled: true });
        }
    }

    pub(crate) fn queue_details_toggle(&mut self, node: NodeId, mut was_open: bool) {
        // Coalescing preserves the first old state and queues the latest task last.
        if !self.events.toggling.insert(node) {
            self.page.dom_tasks.retain(|task| {
                if let DomTask::Toggle(n, old) = task {
                    if *n == node { was_open = *old; return false; }
                }
                true
            });
        }
        self.page.dom_tasks.push_back(DomTask::Toggle(node, was_open));
    }
}

impl crate::session::PageSession {
    pub(crate) fn run_dom_task(&mut self, events: &mut crate::session::Events) {
        let Some(task) = self.host.page.dom_tasks.pop_front() else { return };
        self.host.events.defer_dom_tasks = true;
        match task {
            DomTask::ScriptError(node) => {
                self.fire_node(node, "error", "Event", false, false, Default::default(), events);
            }
            DomTask::Toggle(node, was_open) => {
                self.host.events.toggling.remove(&node);
                let state = |open| if open { "open" } else { "closed" };
                let attrs = [("oldState", state(was_open)), ("newState", state(self.host.page.dom.has_attr(node, "open")))];
                self.fire_node(node, "toggle", "ToggleEvent", false, false, EventInit { strings: &attrs, ..Default::default() }, events);
            }
            DomTask::Rejection { promise, reason, handled } => {
                self.invoke_callback(|cx| {
                    let p = cx.root(JsValue::from_obj(promise));
                    cx.root(reason);
                    let Some((realm, caught)) = cx.vm.promise_notification(promise) else { return Ok(()) };
                    if !handled && caught { return Ok(()); }
                    let frame = with_host(cx, |_, h| Ok(h.frames.isolated_realms.get(&realm)
                        .filter(|r| h.is_active_doc(r.doc)).map(|r| r.iframe)))?;
                    if realm.0 != 0 && frame.is_none() { return Ok(()); }
                    crate::frames::with_frame(cx, Some(frame), |cx| {
                        let kind = if handled { "rejectionhandled" } else { "unhandledrejection" };
                        let ev = with_host(cx, |vm, h| {
                            let mut live = LiveEvent::new(kind, false, !handled, JsValue::NULL);
                            live.exception = Some(Box::new(ExceptionFields::Rejection { promise: p, reason }));
                            Ok(h.new_event(vm, "PromiseRejectionEvent", live).1)
                        })?;
                        let window = JsValue::from_obj(cx.vm.global);
                        let allowed = dispatch(cx, window, ev)?;
                        if !handled {
                            cx.vm.finish_rejection_report(promise);
                            if allowed { crate::js_host::report_throw(cx, reason)?; }
                        }
                        Ok(())
                    })
                });
            }
        }
        self.host.events.defer_dom_tasks = false;
    }

    pub(crate) fn fire(&mut self, node: Option<NodeId>, kind: &str, class: &str, bubbles: bool, cancelable: bool,
        init: EventInit<'_>, events: &mut crate::session::Events) -> bool {
        self.fire_at(node.map_or(FireTarget::Window, FireTarget::Node), kind, class, bubbles, cancelable, init, events)
    }

    pub(crate) fn fire_at(&mut self, target: FireTarget, kind: &str, class: &str, bubbles: bool, cancelable: bool,
        init: EventInit<'_>, events: &mut crate::session::Events) -> bool {
        // Motion events have no default action. Keep the task checkpoint
        // even when no listener can see the event or its legacy spelling.
        let silent = init.motion.is_some() && matches!(target, FireTarget::Node(n)
            if !self.host.events.has_any_listener(&self.host.page.dom, n, kind)
                && !legacy_event_type(kind).is_some_and(|ty| self.host.events.has_any_listener(&self.host.page.dom, n, ty)));
        let Some(result) = self.script_entry(|cx| {
            if silent { return Ok(true); }
            let owner_frame = match target {
                FireTarget::Node(n) | FireTarget::Canvas(n) => with_host(cx, |_, h| {
                    let doc = h.owner_document(n);
                    Ok(if doc == h.page.doc { None } else { h.frames.frame_of_doc(doc).map(Some) })
                })?,
                _ => None,
            };
            crate::frames::with_frame(cx, owner_frame, |cx| {
                let state = init.state.map(|s| crate::web_apis::arrived_state(cx, cx.vm.global, s)).transpose()?;
                let (target, event) = with_host(cx, |vm, h| {
                    let target = match target {
                        FireTarget::Node(n) => h.wrap_node(vm, n),
                        FireTarget::Canvas(n) => h.wrapper(n, crate::js_host::WrapperKind::CanvasContext)
                            .map(|obj| crate::js_host::internal(vm, JsValue::from_obj(obj), 0))
                            .filter(|canvas| canvas.is_object()).unwrap_or_else(|| h.wrap_node(vm, n)),
                        FireTarget::Window => JsValue::from_obj(vm.global),
                        #[cfg(feature = "webgl")]
                        FireTarget::Object(o) => o,
                    };
                    let mut live = LiveEvent::new(kind, bubbles, cancelable, JsValue::NULL);
                    live.motion = init.motion.map(Box::new);
                    live.pseudo = init.pseudo;
                    live.event.composed |= init.composed;
                    let (_, ev) = h.new_event(vm, class, live);
                    let obj = ev.as_obj().unwrap();
                    if let Some(state) = state { field(vm, obj, "state", state); }
                    if class == "FocusEvent" {
                        crate::focus_js::describe(vm, h, ev, init.related_target);
                    } else if let Some(node) = init.related_target {
                        let related = h.wrap_node(vm, node);
                        field(vm, obj, "relatedTarget", related);
                    }
                    for (key, node) in init.snap_targets.into_iter().flat_map(|t| ["snapTargetBlock", "snapTargetInline"].into_iter().zip(t)) {
                        let target = node.map_or(JsValue::NULL, |n| h.wrap_node(vm, n));
                        field(vm, obj, key, target);
                    }
                    let violation = class == "SecurityPolicyViolationEvent";
                    let set = |vm: &mut Vm, key: &str, v: JsValue| if violation { crate::csp::set_event_attribute(vm, h, obj, key, v); } else { field(vm, obj, key, v); };
                    for &(key, s) in init.strings { let v = vm.new_string(s); set(vm, key, v); }
                    for &(key, n) in init.numbers { set(vm, key, JsValue::number(n)); }
                    for &(key, b) in init.flags { field(vm, obj, key, JsValue::from_bool(b)); }
                    Ok((target, ev))
                })?;
                dispatch(cx, target, event)
            })
        }) else { return true };
        let allowed = match result { Ok(v) => v, Err(e) => { self.report_error(e); false } };
        self.microtasks(events);
        self.after_turn(events);
        allowed
    }
}
