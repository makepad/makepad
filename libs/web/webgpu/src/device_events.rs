#![forbid(unsafe_code)]

//! `GPUDevice` as an event target and `GPUUncapturedErrorEvent`: `addEventListener` (with
//! `once`, `capture` and `{ handleEvent }` listener objects), `removeEventListener`,
//! `dispatchEvent`, the `onuncapturederror` event handler attribute (one listener that keeps its
//! place while it is non-null), and delivery of the errors no error scope captured.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsException, JsValue, ObjId};

use crate::helpers::{
    accessor, arg, define_data_field, define_readonly_field, gpu_error_object, method, opt_bool, own, prop,
    throw_dom_exception, with_state,
};
use crate::{HostClass, WebGpuHostState};

/// One registered listener of a device, in registration order (`id` grows). The
/// `onuncapturederror` attribute is the listener with `handler` set: changing the attribute
/// replaces its callback in place, `null` removes it.
pub(crate) struct DeviceListener {
    pub id: u64,
    pub ty: String,
    pub cb: JsValue,
    pub capture: bool,
    pub once: bool,
    pub handler: bool,
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let dev_p = state.proto(HostClass::GpuDevice);
    accessor(vm, dev_p, "onuncapturederror", Some(device_get_onuncaptured), Some(device_set_onuncaptured));
    method(vm, dev_p, "addEventListener", 2, device_add_event_listener);
    method(vm, dev_p, "removeEventListener", 2, device_remove_event_listener);
    method(vm, dev_p, "dispatchEvent", 1, device_dispatch_event);

    // The event is a script object of its own (not a DOM `Event` the runtime made), so it carries
    // the cancelation and propagation steps the listeners call.
    let ev_p = state.proto(HostClass::GpuUncapturedErrorEvent);
    method(vm, ev_p, "preventDefault", 0, event_prevent_default);
    method(vm, ev_p, "stopPropagation", 0, |_, _, _| Ok(JsValue::UNDEFINED));
    method(vm, ev_p, "stopImmediatePropagation", 0, event_stop_immediate);
}

/// A `GPUUncapturedErrorEvent` of `ty` carrying `error`. The user agent's own events (`trusted`)
/// are cancelable and target their device; a constructed one takes `bubbles` and `cancelable`
/// from its init dictionary and has no target until dispatched.
pub(crate) fn new_uncaptured_event(vm: &mut Vm, s: &WebGpuHostState, ty: &str, error: JsValue, target: JsValue, init: [bool; 2], trusted: bool) -> ObjId {
    let ev = vm.alloc_ordinary(Some(s.proto(HostClass::GpuUncapturedErrorEvent)));
    let ty = vm.new_string(ty);
    define_readonly_field(vm, ev, "type", ty);
    define_readonly_field(vm, ev, "error", error);
    define_readonly_field(vm, ev, "bubbles", JsValue::from_bool(init[0]));
    define_readonly_field(vm, ev, "cancelable", JsValue::from_bool(init[1]));
    define_readonly_field(vm, ev, "isTrusted", JsValue::from_bool(trusted));
    define_readonly_field(vm, ev, "target", target);
    define_readonly_field(vm, ev, "currentTarget", target);
    define_data_field(vm, ev, "defaultPrevented", JsValue::FALSE);
    ev
}

/// `new GPUUncapturedErrorEvent(type, { error, bubbles, cancelable })`.
pub(crate) fn uncaptured_event_ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("GPUUncapturedErrorEvent requires new"));
    }
    let ty = cx.to_string(arg(args, 0))?.to_string();
    let init = arg(args, 1);
    if init.is_nullish() {
        return Err(cx.vm.type_error("GPUUncapturedErrorEventInit is required"));
    }
    let bubbles = opt_bool(cx, init, "bubbles", false)?;
    let cancelable = opt_bool(cx, init, "cancelable", false)?;
    let error = prop(cx, init, "error")?;
    let gpu_error_ctor = with_state(cx, |_, s| Ok(JsValue::from_obj(s.ctor(HostClass::GpuError))))?;
    if !cx.ordinary_has_instance(gpu_error_ctor, error)? {
        return Err(cx.vm.type_error("GPUUncapturedErrorEventInit.error must be a GPUError"));
    }
    with_state(cx, |vm, s| Ok(JsValue::from_obj(new_uncaptured_event(vm, s, &ty, error, JsValue::NULL, [bubbles, cancelable], false))))
}

fn event_prevent_default(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if let Some(ev) = this.as_obj() {
        let cancelable = prop(cx, this, "cancelable")?;
        if cx.vm.truthy(cancelable) {
            define_data_field(cx.vm, ev, "defaultPrevented", JsValue::TRUE);
        }
    }
    Ok(JsValue::UNDEFINED)
}

/// Stops the innermost dispatch of this event: no listener after the running one is called.
fn event_stop_immediate(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |_, s| {
        if let Some(frame) = s.dispatching.iter_mut().rev().find(|(ev, _)| Some(*ev) == this.as_obj()) {
            frame.1 = true;
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn device_get_onuncaptured(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        let d = s.devices.get(&id);
        Ok(d.and_then(|d| d.listeners.iter().find(|l| l.handler)).map_or(JsValue::NULL, |l| l.cb))
    })
}

fn device_set_onuncaptured(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(args, 0);
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        let callable = vm.is_callable(v);
        let fresh = s.fresh_id();
        if let Some(d) = s.devices.get_mut(&id) {
            match (d.listeners.iter_mut().find(|l| l.handler), callable) {
                (Some(l), true) => l.cb = v,
                (None, true) => d.listeners.push(DeviceListener {
                    id: fresh, ty: "uncapturederror".into(), cb: v, capture: false, once: false, handler: true,
                }),
                (_, false) => d.listeners.retain(|l| !l.handler),
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

/// The `capture` of an `options` argument: a boolean, or an object's `capture` member.
fn capture_of(cx: &mut JsContext<'_>, opts: JsValue) -> JsResult<bool> {
    if opts.as_obj().is_some() { opt_bool(cx, opts, "capture", false) } else { Ok(cx.vm.truthy(opts)) }
}

fn device_add_event_listener(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ty = cx.to_string(arg(args, 0))?.to_string();
    let cb = arg(args, 1);
    let opts = arg(args, 2);
    let capture = capture_of(cx, opts)?;
    let once = if opts.as_obj().is_some() { opt_bool(cx, opts, "once", false)? } else { false };
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        if cb.as_obj().is_some() {
            let fresh = s.fresh_id();
            if let Some(d) = s.devices.get_mut(&id) {
                if !d.listeners.iter().any(|l| !l.handler && l.ty == ty && l.cb == cb && l.capture == capture) {
                    d.listeners.push(DeviceListener { id: fresh, ty, cb, capture, once, handler: false });
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn device_remove_event_listener(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ty = cx.to_string(arg(args, 0))?.to_string();
    let cb = arg(args, 1);
    let capture = capture_of(cx, arg(args, 2))?;
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        if let Some(d) = s.devices.get_mut(&id) {
            d.listeners.retain(|l| l.handler || !(l.ty == ty && l.cb == cb && l.capture == capture));
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn device_dispatch_event(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = HostClass::GpuDevice.receiver(cx, this)?;
    let ev = arg(args, 0);
    // An `Event` (the realm's, or with none installed this module's own event class).
    let event_ctor = with_state(cx, |vm, s| {
        let global = vm.global;
        Ok(own(vm, global, "Event").as_obj().map_or(JsValue::from_obj(s.ctor(HostClass::GpuUncapturedErrorEvent)), JsValue::from_obj))
    })?;
    if ev.as_obj().is_none() || !cx.ordinary_has_instance(event_ctor, ev)? {
        return Err(cx.vm.type_error("GPUDevice.dispatchEvent requires an Event"));
    }
    let ty_v = prop(cx, ev, "type")?;
    let ty = cx.to_string(ty_v)?.to_string();
    dispatch(cx, id, this, &ty, ev)?;
    let prevented = prop(cx, ev, "defaultPrevented")?;
    Ok(JsValue::from_bool(!cx.vm.truthy(prevented)))
}

/// Calls the device's `ty` listeners in registration order with `ev`: each listener still
/// registered when its turn comes (with its callback of that moment), a `once` listener removed
/// before it runs, and none after one that stopped immediate propagation. A listener object's
/// `handleEvent` is called on it; a throwing listener does not stop the others, but a spent
/// script budget ends the dispatch. Dispatching an event that is being dispatched throws.
pub(crate) fn dispatch(cx: &mut JsContext<'_>, dev_id: u64, dev_obj: JsValue, ty: &str, ev: JsValue) -> JsResult<()> {
    let Some(ev_obj) = ev.as_obj() else { return Ok(()) };
    let ids: Vec<u64> = with_state(cx, |vm, s| {
        if s.dispatching.iter().any(|(e, _)| *e == ev_obj) {
            return Err(throw_dom_exception(vm, "InvalidStateError", "The event is already being dispatched"));
        }
        s.dispatching.push((ev_obj, false));
        // The device's own events point at it; a script's event of this module's class does too.
        if vm.object_proto(ev_obj) == Some(s.proto(HostClass::GpuUncapturedErrorEvent)) {
            define_readonly_field(vm, ev_obj, "target", dev_obj);
            define_readonly_field(vm, ev_obj, "currentTarget", dev_obj);
        }
        Ok(s.devices.get(&dev_id).map_or_else(Vec::new, |d| d.listeners.iter().filter(|l| l.ty == ty).map(|l| l.id).collect()))
    })?;
    cx.root(ev);
    cx.root(dev_obj);
    let mut result = Ok(());
    for id in ids {
        let cb = with_state(cx, |_, s| {
            let Some(d) = s.devices.get_mut(&dev_id) else { return Ok(None) };
            let Ok(pos) = d.listeners.binary_search_by_key(&id, |l| l.id) else { return Ok(None) };
            let cb = d.listeners[pos].cb;
            if d.listeners[pos].once {
                d.listeners.remove(pos);
            }
            Ok(Some(cb))
        })?;
        let Some(cb) = cb else { continue };
        let called = if cx.vm.is_callable(cb) {
            cx.call(cb, dev_obj, &[ev])
        } else {
            match prop(cx, cb, "handleEvent") {
                Ok(f) if cx.vm.is_callable(f) => cx.call(f, cb, &[ev]),
                Ok(_) => Err(JsException::Thrown(JsValue::UNDEFINED)),
                Err(e) => Err(e),
            }
        };
        if let Err(JsException::BudgetExceeded) = called {
            result = Err(JsException::BudgetExceeded);
            break;
        }
        let stopped = with_state(cx, |_, s| Ok(s.dispatching.last().is_some_and(|f| f.1)))?;
        if stopped {
            break;
        }
    }
    with_state(cx, |_, s| {
        s.dispatching.pop();
        Ok(())
    })?;
    result
}

/// Fires `uncapturederror` on every device with errors no scope captured (a queued microtask).
/// Each event is made and rooted only when its turn comes, so the ones before it can be freed.
pub(crate) fn flush_uncaptured_errors(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let dev_ids = with_state(cx, |_, s| Ok(std::mem::take(&mut s.pending_uncaptured_devices)))?;
    for dev_id in dev_ids {
        let Some((dev_obj, errs)) = with_state(cx, |_, s| {
            Ok(s.devices.get_mut(&dev_id).map(|d| (JsValue::from_obj(d.device_obj), std::mem::take(&mut d.pending_uncaptured))))
        })?
        else {
            continue;
        };
        cx.root(dev_obj);
        for (kind, msg) in errs {
            let mark = cx.vm.temp_roots.len();
            let ev = with_state(cx, |vm, s| {
                let err = gpu_error_object(vm, s, kind, &msg);
                vm.temp_roots.push(err);
                Ok(JsValue::from_obj(new_uncaptured_event(vm, s, "uncapturederror", err, dev_obj, [false, true], true)))
            })?;
            let fired = dispatch(cx, dev_id, dev_obj, "uncapturederror", ev);
            cx.vm.temp_roots.truncate(mark);
            fired?;
        }
    }
    Ok(JsValue::UNDEFINED)
}
