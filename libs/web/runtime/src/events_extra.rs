#![forbid(unsafe_code)]
//! Extra DOM Event subclasses (`UIEvent`, `FocusEvent`, `WheelEvent`, `CompositionEvent`,
//! `BeforeUnloadEvent`, `HashChangeEvent`, `StorageEvent`, `DragEvent`, `TextEvent`, etc.),
//! full `Document.createEvent` alias mapping, `window.event`, prefixed animation/transition
//! event handlers, and WHATWG DOM §2.9 3-phase click activation behavior.
use crate::dom_adapter::{is_checked, is_disabled, is_link};
use crate::events_js::{dispatch, idl, LiveEvent};
use crate::form_build::input_type;
use crate::interaction::{form_owner, is_submit_button, labelled_control, pick_radio, set_checked};
use crate::js_host::{accessor, arg, field, method, with_host, HostAction, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, NativeCallback, ObjId, PropFlags};
use makepad_web_dom::{Dom, ElementData, Event, EventPathStep, Namespace, NodeId};
use makepad_web_net::Url;

pub(crate) const EXTRA_EVENT_INTERFACES: &[(&str, &str)] = &[
    ("FocusEvent", "UIEvent"),
    ("WheelEvent", "MouseEvent"),
    ("DragEvent", "MouseEvent"),
    ("CompositionEvent", "UIEvent"),
    ("TextEvent", "UIEvent"),
    ("BeforeUnloadEvent", "Event"),
    ("HashChangeEvent", "Event"),
    ("StorageEvent", "Event"),
    ("DeviceMotionEvent", "Event"),
    ("DeviceOrientationEvent", "Event"),
    ("PopStateEvent", "Event"),
    ("PageTransitionEvent", "Event"),
    ("SubmitEvent", "Event"),
    ("FormDataEvent", "Event"),
    ("ToggleEvent", "Event"),
    ("TouchEvent", "UIEvent"),
    ("GamepadEvent", "Event"),
];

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

pub(crate) fn extra_constructor(name: &str) -> Option<NativeCallback> {
    match name {
        "UIEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "UIEvent")),
        "FocusEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "FocusEvent")),
        "WheelEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "WheelEvent")),
        "DragEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "DragEvent")),
        "CompositionEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "CompositionEvent")),
        "TextEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "TextEvent")),
        "BeforeUnloadEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "BeforeUnloadEvent")),
        "HashChangeEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "HashChangeEvent")),
        "StorageEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "StorageEvent")),
        "DeviceMotionEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "DeviceMotionEvent")),
        "DeviceOrientationEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "DeviceOrientationEvent")),
        "PopStateEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "PopStateEvent")),
        "PageTransitionEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "PageTransitionEvent")),
        "SubmitEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "SubmitEvent")),
        "FormDataEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "FormDataEvent")),
        "ToggleEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "ToggleEvent")),
        "TouchEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "TouchEvent")),
        "GamepadEvent" => Some(|cx, _, a| crate::events_js::construct_event(cx, a, "GamepadEvent")),
        _ => None,
    }
}

fn read(cx: &mut JsContext, obj: JsValue, key: &str) -> JsResult<JsValue> {
    if !obj.is_object() { return Ok(JsValue::UNDEFINED); }
    let atom = cx.vm.atoms.intern(key);
    cx.get_v(obj, atom)
}

pub(crate) fn init_subclass_fields(cx: &mut JsContext, obj: ObjId, class: &str, init: JsValue) -> JsResult<()> {
    let keys: &[&str] = match class {
        "UIEvent" => &["view"],
        "FocusEvent" => &["view", "relatedTarget"],
        "PointerEvent" => &[
            "view", "ctrlKey", "shiftKey", "altKey", "metaKey",
            "screenX", "screenY", "clientX", "clientY", "pageX", "pageY",
            "movementX", "movementY", "button", "buttons", "relatedTarget",
            "pointerId", "pointerType", "isPrimary", "width", "height", "pressure",
        ],
        "MouseEvent" | "DragEvent" => &[
            "view", "ctrlKey", "shiftKey", "altKey", "metaKey",
            "screenX", "screenY", "clientX", "clientY", "button", "buttons", "relatedTarget",
            "pageX", "pageY", "movementX", "movementY",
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
        "TransitionEvent" => &["propertyName", "elapsedTime", "pseudoElement"],
        "AnimationEvent" => &["animationName", "elapsedTime", "pseudoElement"],
        "CloseEvent" => &["code", "reason", "wasClean"],
        "MessageEvent" => &["data", "origin", "lastEventId", "source", "ports"],
        "ProgressEvent" => {
            let lcr = read(cx, init, "lengthComputable")?;
            let lc = cx.vm.truthy(lcr);
            let lr = read(cx, init, "loaded")?;
            let loaded = if lr.is_undefined() { 0. } else { cx.to_number(lr)? };
            let tr = read(cx, init, "total")?;
            let total = if tr.is_undefined() { 0. } else { cx.to_number(tr)? };
            with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, JsValue::from_obj(obj), HostClass::Event)?;
                h.live_events.get_mut(&id).unwrap().progress = Some((lc, loaded, total));
                Ok(())
            })?;
            return Ok(());
        }
        "PromiseRejectionEvent" => &["promise", "reason"],
        "ErrorEvent" => &["message", "filename", "lineno", "colno", "error"],
        "HashChangeEvent" => &["oldURL", "newURL"],
        "StorageEvent" => &["key", "oldValue", "newValue", "url", "storageArea"],
        "PopStateEvent" => &["state"],
        "PageTransitionEvent" => &["persisted"],
        "SubmitEvent" => &["submitter"],
        "ToggleEvent" => &["oldState", "newState"],
        _ => &[],
    };
    for &key in keys {
        let raw = read(cx, init, key)?;
        let v = match key {
            "view" => {
                if raw.is_nullish() {
                    JsValue::NULL
                } else {
                    let is_win = with_host(cx, |vm, h| {
                        Ok(raw.as_obj().is_some_and(|o| o == h.frames.root_global_or(vm) || h.frames.by_window.contains_key(&o)))
                    })?;
                    if !is_win {
                        return Err(cx.vm.type_error("UIEvent view must be a Window or null"));
                    }
                    raw
                }
            }
            "relatedTarget" | "source" | "storageArea" | "submitter" | "state" => {
                if raw.is_nullish() { JsValue::NULL } else { raw }
            }
            "data" if matches!(class, "CompositionEvent" | "TextEvent") => {
                let s = if raw.is_undefined() { String::new() } else { cx.to_string(raw)?.to_string() };
                cx.vm.new_string(&s)
            }
            "data" if matches!(class, "MessageEvent" | "InputEvent") && raw.is_undefined() => JsValue::NULL,
            "ports" if raw.is_undefined() => JsValue::from_obj(cx.vm.new_array(vec![])),
            "reason" if class == "PromiseRejectionEvent" => raw,
            "key" if class == "StorageEvent" => if raw.is_nullish() { JsValue::NULL } else { let s = cx.to_string(raw)?; cx.vm.new_string(&s) },
            "oldValue" | "newValue" => if raw.is_nullish() { JsValue::NULL } else { let s = cx.to_string(raw)?; cx.vm.new_string(&s) },
            "ctrlKey" | "shiftKey" | "altKey" | "metaKey" | "repeat" | "isComposing"
                | "wasClean" | "lengthComputable" | "persisted" | "isPrimary" => JsValue::from_bool(cx.vm.truthy(raw)),
            "screenX" | "screenY" | "clientX" | "clientY" | "button" | "buttons"
                | "location" | "charCode" | "keyCode" | "which" | "deltaMode"
                | "pageX" | "pageY" | "offsetX" | "offsetY" | "movementX" | "movementY"
                | "lineno" | "colno" | "pointerId" => {
                JsValue::number(if raw.is_undefined() { 0. } else { f64::from(cx.to_int32(raw)?) })
            }
            "deltaX" | "deltaY" | "deltaZ" | "elapsedTime" | "loaded" | "total" | "width" | "height" | "pressure" => {
                JsValue::number(if raw.is_undefined() { 0. } else { cx.to_number(raw)? })
            }
            "code" if class == "CloseEvent" => {
                JsValue::number(if raw.is_undefined() { 0. } else { cx.to_number(raw)? })
            }
            "key" | "code" | "reason" | "origin" | "lastEventId" | "propertyName"
                | "animationName" | "pseudoElement" | "message" | "filename"
                | "oldURL" | "newURL" | "url" | "inputType" | "pointerType"
                | "oldState" | "newState" => {
                let s = if raw.is_undefined() { String::new() } else { cx.to_string(raw)?.to_string() };
                cx.vm.new_string(&s)
            }
            _ => raw,
        };
        field(cx.vm, obj, key, v);
    }
    Ok(())
}

pub(crate) fn install_window_event_accessor(vm: &mut Vm, win: ObjId) {
    accessor(
        vm,
        win,
        "event",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let w = t.as_obj().unwrap_or_else(|| h.frames.root_global_or(vm));
            Ok(h.events.current_events.get(&w).copied().unwrap_or(JsValue::UNDEFINED))
        })),
        Some(|cx, t, a| {
            let Some(obj) = t.as_obj() else { return Ok(JsValue::UNDEFINED) };
            let key = cx.vm.atoms.intern("event");
            cx.vm.define_value(obj, key, arg(a, 0), PropFlags::DEFAULT);
            Ok(JsValue::UNDEFINED)
        }),
    );
}

/// CSSOM View §10 `MouseEvent.prototype.{offsetX, offsetY}`: coordinates relative
/// to the padding edge of `event.target` while dispatching, else `pageX`/`pageY`.
fn mouse_offset_coord(cx: &mut JsContext, t: JsValue, is_x: bool) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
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
                        let mapped = crate::observers_js::mapped_rect(&h.paint_tree, idx, pb, None);
                        let edge = f64::from(if is_x { mapped.x } else { mapped.y });
                        return Ok(JsValue::number(client - edge));
                    }
                }
            }
        }
        let page = crate::js_host::own(vm, ev_obj, if is_x { "pageX" } else { "pageY" })
            .as_number()
            .unwrap_or(0.0);
        Ok(JsValue::number(if page != 0.0 { page } else { client }))
    })
}

pub(crate) fn install_extra(vm: &mut Vm, h: &WebHost) {
    let et = h.protos["EventTarget"];
    for (prop_name, event_type) in [
        ("onwebkitanimationstart", "webkitAnimationStart"),
        ("onwebkitanimationiteration", "webkitAnimationIteration"),
        ("onwebkitanimationend", "webkitAnimationEnd"),
        ("onwebkittransitionend", "webkitTransitionEnd"),
        ("ontoggle", "toggle"),
    ] {
        accessor(
            vm,
            et,
            prop_name,
            Some(match event_type {
                "webkitAnimationStart" => |cx, t, _| idl(cx, t, "webkitAnimationStart", None),
                "webkitAnimationIteration" => |cx, t, _| idl(cx, t, "webkitAnimationIteration", None),
                "webkitAnimationEnd" => |cx, t, _| idl(cx, t, "webkitAnimationEnd", None),
                "webkitTransitionEnd" => |cx, t, _| idl(cx, t, "webkitTransitionEnd", None),
                _ => |cx, t, _| idl(cx, t, "toggle", None),
            }),
            Some(match event_type {
                "webkitAnimationStart" => |cx, t, a| idl(cx, t, "webkitAnimationStart", Some(arg(a, 0))),
                "webkitAnimationIteration" => |cx, t, a| idl(cx, t, "webkitAnimationIteration", Some(arg(a, 0))),
                "webkitAnimationEnd" => |cx, t, a| idl(cx, t, "webkitAnimationEnd", Some(arg(a, 0))),
                "webkitTransitionEnd" => |cx, t, a| idl(cx, t, "webkitTransitionEnd", Some(arg(a, 0))),
                _ => |cx, t, a| idl(cx, t, "toggle", Some(arg(a, 0))),
            }),
        );
    }
    install_window_event_accessor(vm, vm.global);
    let mouse = h.protos["MouseEvent"];
    accessor(vm, mouse, "offsetX", Some(|cx, t, _| mouse_offset_coord(cx, t, true)), None);
    accessor(vm, mouse, "offsetY", Some(|cx, t, _| mouse_offset_coord(cx, t, false)), None);

    let kb = h.protos["KeyboardEvent"];
    method(vm, kb, "initKeyboardEvent", 1, |cx, t, a| {
        if a.is_empty() { return Err(cx.vm.type_error("Missing event type")); }
        let ty = cx.to_string(a[0])?;
        let bubbles = cx.vm.truthy(arg(a, 1));
        let cancelable = cx.vm.truthy(arg(a, 2));
        let view = if arg(a, 3).is_nullish() { JsValue::NULL } else { arg(a, 3) };
        let key = if arg(a, 4).is_undefined() { String::new() } else { cx.to_string(arg(a, 4))?.to_string() };
        let loc = if arg(a, 5).is_undefined() { 0 } else { cx.to_uint32(arg(a, 5))? };
        let ctrl = cx.vm.truthy(arg(a, 6));
        let alt = cx.vm.truthy(arg(a, 7));
        let shift = cx.vm.truthy(arg(a, 8));
        let meta = cx.vm.truthy(arg(a, 9));
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::Event)?;
            let live = h.live_events.get_mut(&id).unwrap();
            if !live.dispatching {
                let composed = live.event.composed;
                live.event = Event::new(&ty, bubbles, cancelable);
                live.event.composed = composed;
                live.initialized = true;
                live.trusted = false;
                live.stop_immediate = false;
                live.target = JsValue::NULL;
                if let Some(obj) = t.as_obj() {
                    field(vm, obj, "view", view);
                    let kv = vm.new_string(&key);
                    field(vm, obj, "key", kv);
                    field(vm, obj, "location", JsValue::number(f64::from(loc)));
                    field(vm, obj, "ctrlKey", JsValue::from_bool(ctrl));
                    field(vm, obj, "altKey", JsValue::from_bool(alt));
                    field(vm, obj, "shiftKey", JsValue::from_bool(shift));
                    field(vm, obj, "metaKey", JsValue::from_bool(meta));
                }
            }
            Ok(JsValue::UNDEFINED)
        })
    });
    let ui = h.protos["UIEvent"];
    method(vm, ui, "initUIEvent", 1, |cx, t, a| {
        if a.is_empty() { return Err(cx.vm.type_error("Missing event type")); }
        let ty = cx.to_string(a[0])?;
        let bubbles = cx.vm.truthy(arg(a, 1));
        let cancelable = cx.vm.truthy(arg(a, 2));
        let view = if arg(a, 3).is_nullish() { JsValue::NULL } else { arg(a, 3) };
        let detail = if arg(a, 4).is_undefined() { 0 } else { cx.to_int32(arg(a, 4))? };
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::Event)?;
            let live = h.live_events.get_mut(&id).unwrap();
            if !live.dispatching {
                let composed = live.event.composed;
                live.event = Event::new(&ty, bubbles, cancelable);
                live.event.composed = composed;
                live.initialized = true;
                live.trusted = false;
                live.stop_immediate = false;
                live.target = JsValue::NULL;
                live.detail = JsValue::number(f64::from(detail));
                if let Some(obj) = t.as_obj() { field(vm, obj, "view", view); }
            }
            Ok(JsValue::UNDEFINED)
        })
    });
    let mouse = h.protos["MouseEvent"];
    method(vm, mouse, "initMouseEvent", 1, |cx, t, a| {
        if a.is_empty() { return Err(cx.vm.type_error("Missing event type")); }
        let ty = cx.to_string(a[0])?;
        let bubbles = cx.vm.truthy(arg(a, 1));
        let cancelable = cx.vm.truthy(arg(a, 2));
        let view = if arg(a, 3).is_nullish() { JsValue::NULL } else { arg(a, 3) };
        let detail = if arg(a, 4).is_undefined() { 0 } else { cx.to_int32(arg(a, 4))? };
        let screen_x = if arg(a, 5).is_undefined() { 0 } else { cx.to_int32(arg(a, 5))? };
        let screen_y = if arg(a, 6).is_undefined() { 0 } else { cx.to_int32(arg(a, 6))? };
        let client_x = if arg(a, 7).is_undefined() { 0 } else { cx.to_int32(arg(a, 7))? };
        let client_y = if arg(a, 8).is_undefined() { 0 } else { cx.to_int32(arg(a, 8))? };
        let ctrl = cx.vm.truthy(arg(a, 9));
        let alt = cx.vm.truthy(arg(a, 10));
        let shift = cx.vm.truthy(arg(a, 11));
        let meta = cx.vm.truthy(arg(a, 12));
        let button = if arg(a, 13).is_undefined() { 0 } else { cx.to_int32(arg(a, 13))? };
        let related = if arg(a, 14).is_nullish() { JsValue::NULL } else { arg(a, 14) };
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::Event)?;
            let live = h.live_events.get_mut(&id).unwrap();
            if !live.dispatching {
                let composed = live.event.composed;
                live.event = Event::new(&ty, bubbles, cancelable);
                live.event.composed = composed;
                live.initialized = true;
                live.trusted = false;
                live.stop_immediate = false;
                live.target = JsValue::NULL;
                live.detail = JsValue::number(f64::from(detail));
                if let Some(obj) = t.as_obj() {
                    field(vm, obj, "view", view);
                    field(vm, obj, "screenX", JsValue::number(f64::from(screen_x)));
                    field(vm, obj, "screenY", JsValue::number(f64::from(screen_y)));
                    field(vm, obj, "clientX", JsValue::number(f64::from(client_x)));
                    field(vm, obj, "clientY", JsValue::number(f64::from(client_y)));
                    field(vm, obj, "ctrlKey", JsValue::from_bool(ctrl));
                    field(vm, obj, "altKey", JsValue::from_bool(alt));
                    field(vm, obj, "shiftKey", JsValue::from_bool(shift));
                    field(vm, obj, "metaKey", JsValue::from_bool(meta));
                    field(vm, obj, "button", JsValue::number(f64::from(button)));
                    field(vm, obj, "relatedTarget", related);
                }
            }
            Ok(JsValue::UNDEFINED)
        })
    });
    let bu = h.protos["BeforeUnloadEvent"];
    let rv = vm.new_string("");
    let k = vm.atoms.intern("returnValue");
    vm.define_value(bu, k, rv, PropFlags::DEFAULT);
    let pe = h.protos["ProgressEvent"];
    accessor(vm, pe, "lengthComputable", Some(|cx, t, _| progress_field(cx, t, 0)), None);
    accessor(vm, pe, "loaded", Some(|cx, t, _| progress_field(cx, t, 1)), None);
    accessor(vm, pe, "total", Some(|cx, t, _| progress_field(cx, t, 2)), None);
}

fn progress_field(cx: &mut JsContext, t: JsValue, idx: u8) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::Event)?;
        let Some((lc, loaded, total)) = h.live_events.get(&id).and_then(|e| e.progress) else {
            return Err(vm.type_error("Incompatible ProgressEvent receiver"));
        };
        Ok(match idx {
            0 => JsValue::from_bool(lc),
            1 => JsValue::number(loaded),
            _ => JsValue::number(total),
        })
    })
}

pub(crate) fn legacy_event_type(ty: &str) -> Option<&'static str> {
    match ty {
        "transitionend" => Some("webkitTransitionEnd"),
        "animationstart" => Some("webkitAnimationStart"),
        "animationiteration" => Some("webkitAnimationIteration"),
        "animationend" => Some("webkitAnimationEnd"),
        _ => None,
    }
}

/// HTML "report an exception": dispatches a cancelable `ErrorEvent("error")`
/// on the target window; logs via `report_throw` if uncanceled.
pub(crate) fn report_listener_exception(cx: &mut JsContext, target_win: Option<ObjId>, err: JsValue) -> JsResult<()> {
    report_exception_on(cx, target_win, err, "", 0, 0)
}

pub(crate) fn report_exception_at(cx: &mut JsContext, err: JsValue, filename: &str, lineno: u32, colno: u32) -> JsResult<()> {
    report_exception_on(cx, None, err, filename, lineno, colno)
}

pub(crate) fn report_exception_on(
    cx: &mut JsContext,
    target_win: Option<ObjId>,
    err: JsValue,
    filename: &str,
    lineno: u32,
    colno: u32,
) -> JsResult<()> {
    let mark = cx.root_mark();
    cx.root(err);
    let win_id = with_host(cx, |vm, h| {
        Ok(target_win.unwrap_or_else(|| {
            h.frames.active_frame
                .and_then(|f| h.frames.by_iframe.get(&f).and_then(|st| st.window()))
                .unwrap_or_else(|| h.frames.root_global_or(vm))
        }))
    })?;
    let already = with_host(cx, |_, h| Ok(h.events.reporting_error.contains(&win_id)))?;
    if already {
        let res = crate::js_host::report_throw(cx, err);
        cx.root_reset(mark);
        return res;
    }
    let message = match crate::js_host::format_value(cx, err) {
        Ok(s) => s,
        Err(_) => "Uncaught exception".into(),
    };
    let setup = with_host(cx, |vm, h| {
        h.events.reporting_error.insert(win_id);
        let mut live = LiveEvent::new("error", false, true, JsValue::NULL);
        live.trusted = true;
        let (_, ev) = h.new_event(vm, "ErrorEvent", live);
        let obj = ev.as_obj().unwrap();
        let msg_v = vm.new_string(&message);
        let file_v = vm.new_string(filename);
        field(vm, obj, "message", msg_v);
        field(vm, obj, "filename", file_v);
        field(vm, obj, "lineno", JsValue::number(f64::from(lineno)));
        field(vm, obj, "colno", JsValue::number(f64::from(colno)));
        field(vm, obj, "error", err);
        Ok((JsValue::from_obj(win_id), ev))
    });
    let res = match setup {
        Ok((win, ev)) => {
            let not_canceled = dispatch(cx, win, ev);
            let _ = with_host(cx, |_, h| { h.events.reporting_error.remove(&win_id); Ok(()) });
            match not_canceled {
                Ok(true) => crate::js_host::report_throw(cx, err),
                Ok(false) => Ok(()),
                Err(e) => Err(e),
            }
        }
        Err(e) => {
            let _ = with_host(cx, |_, h| { h.events.reporting_error.remove(&win_id); Ok(()) });
            Err(e)
        }
    };
    cx.root_reset(mark);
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
            if let Some(code) = trimmed.strip_prefix("javascript:").or_else(|| trimmed.strip_prefix("JAVASCRIPT:")) {
                let decoded = percent_decode(code);
                let frame = with_host(cx, |_, h| Ok(h.frames.frame_of_doc(h.owner_document(node))))?;
                let prev = with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, frame)))?;
                let src = cx.vm.new_string(&decoded);
                let eval = JsValue::from_obj(cx.vm.realm.eval_fn);
                let res = cx.call(eval, JsValue::UNDEFINED, &[src]);
                let _ = with_host(cx, |vm, h| { crate::frames::switch_frame(vm, h, prev); Ok(()) });
                res?;
            } else if let Some(url) = with_host(cx, |_, h| {
                let base = h.document_base(h.owner_document(node));
                Ok(Url::parse_with_base(trimmed, &base).ok())
            })? {
                with_host(cx, |_, h| { h.actions.push(HostAction::LocationNavigate { url, replace: false, user_activated: h.has_user_activation() }); Ok(()) })?;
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
            if ok {
                let res = crate::platform_js::submit_with_event(cx, form, Some(node));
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
            let (target, ev) = with_host(cx, |vm, h| {
                let target = h.wrap_node(vm, details);
                let (_, ev) = h.new_event(vm, "ToggleEvent", LiveEvent::new("toggle", false, false, JsValue::NULL));
                Ok((target, ev))
            })?;
            let _ = dispatch(cx, target, ev)?;
        }
        ActivationPlan::Label { control } => {
            let target = with_host(cx, |vm, h| Ok(h.wrap_node(vm, control)))?;
            crate::platform_js::click(cx, target, &[])?;
        }
    }
    Ok(())
}

/// Coerces an inline `onbeforeunload` return value to string while `window.event` is set.
pub(crate) fn coerce_beforeunload(cx: &mut JsContext, val: JsValue, eid: u64) -> JsResult<()> {
    if val.is_nullish() { return Ok(()); }
    let is_bu = with_host(cx, |_, h| Ok(h.live_events.get(&eid).is_some_and(|e| e.event.event_type == "beforeunload")))?;
    if is_bu {
        let _ = cx.to_string(val)?;
    }
    Ok(())
}

pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Default)]
pub(crate) struct EventInit<'a> {
    pub state: Option<Option<&'a str>>,
    pub strings: &'a [(&'a str, &'a str)],
    pub numbers: &'a [(&'a str, f64)],
    pub flags: &'a [(&'a str, bool)],
}

impl crate::session::PageSession {
    /// HTML's "notify about rejected promises": `unhandledrejection` (an
    /// uncanceled one is reported as an error) and `rejectionhandled`, on
    /// the window. The taken promises are rooted before anything allocates.
    pub(crate) fn report_promise_rejections(&mut self, events: &mut crate::session::Events) {
        let Some(js) = &mut self.js else { return };
        let (unhandled, handled) = js.take_promise_rejections();
        if unhandled.is_empty() && handled.is_empty() { return; }
        self.set_fuel(self.config.turn_ops_budget);
        let result = self.js.as_mut().unwrap().with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            for &(p, r) in unhandled.iter().chain(&handled) { cx.root(JsValue::from_obj(p)); cx.root(r); }
            let lists = [("unhandledrejection", unhandled), ("rejectionhandled", handled)];
            let result = lists.into_iter().try_for_each(|(kind, list)| list.into_iter().try_for_each(|(p, r)| {
                let ev = with_host(cx, |vm, h| {
                    let (_, ev) = h.new_event(vm, "PromiseRejectionEvent", LiveEvent::new(kind, false, kind == "unhandledrejection", JsValue::NULL));
                    vm.temp_roots.push(ev);
                    let obj = ev.as_obj().unwrap();
                    field(vm, obj, "promise", JsValue::from_obj(p));
                    field(vm, obj, "reason", r);
                    Ok(ev)
                })?;
                let window = JsValue::from_obj(cx.vm.global);
                if dispatch(cx, window, ev)? && kind == "unhandledrejection" { crate::js_host::report_throw(cx, r)?; }
                Ok(())
            }));
            cx.root_reset(mark);
            result
        });
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        events.append(&mut self.host.events_out);
    }

    pub(crate) fn fire(&mut self, node: Option<NodeId>, kind: &str, class: &str, bubbles: bool, cancelable: bool,
        init: EventInit<'_>, events: &mut crate::session::Events) -> bool {
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = &mut self.js else { return true };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let state = init.state.map(|s| crate::web_apis::parse_state(cx, s)).transpose()?;
            let (target, event) = with_host(cx, |vm, h| {
                let target = match node { Some(n) => h.wrap_node(vm, n), None => JsValue::from_obj(vm.global) };
                let (_, ev) = h.new_event(vm, class, LiveEvent::new(kind, bubbles, cancelable, JsValue::NULL));
                let obj = ev.as_obj().unwrap();
                if let Some(state) = state { field(vm, obj, "state", state); }
                for &(key, s) in init.strings { let v = vm.new_string(s); field(vm, obj, key, v); }
                for &(key, n) in init.numbers { field(vm, obj, key, JsValue::number(n)); }
                for &(key, b) in init.flags { field(vm, obj, key, JsValue::from_bool(b)); }
                Ok((target, ev))
            })?;
            dispatch(cx, target, event)
        });
        self.record_ops();
        let allowed = match result { Ok(v) => v, Err(e) => { self.report_error(e); false } };
        self.microtasks(events);
        self.after_turn(events);
        allowed
    }
}
