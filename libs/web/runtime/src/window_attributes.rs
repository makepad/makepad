#![forbid(unsafe_code)]
//! The attributes of the Window interface. `[Global]` puts them on each window itself as
//! accessors that check their receiver (WebIDL §3.7.6), so every window gets its own
//! functions, made in its realm.
//!
//! Setup code writes plain data properties; [`install`] moves each value into a private
//! slot of the window once nothing writes them any more.

use crate::js_host::{arg, host_parts, with_host, WebHost};
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, NativeCallback, ObjId, PropFlags};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// `[LegacyUnforgeable]` and readonly.
    Unforgeable,
    Readonly,
    /// `[Replaceable]`: assigning puts a data property in its place.
    Replaceable,
    /// A writable string.
    Text,
}

/// The attributes whose value is fixed when the window is made, and those [`live_value`] reads.
const VALUES: [(&str, Kind); 26] = [
    ("window", Kind::Unforgeable),
    ("document", Kind::Unforgeable),
    ("top", Kind::Unforgeable),
    ("self", Kind::Replaceable),
    ("frames", Kind::Replaceable),
    ("parent", Kind::Replaceable),
    ("origin", Kind::Replaceable),
    ("screen", Kind::Replaceable),
    ("navigator", Kind::Readonly),
    ("history", Kind::Readonly),
    ("frameElement", Kind::Readonly),
    ("isSecureContext", Kind::Readonly),
    ("crossOriginIsolated", Kind::Readonly),
    ("status", Kind::Text),
    ("originAgentCluster", Kind::Readonly),
    ("localStorage", Kind::Readonly),
    ("sessionStorage", Kind::Readonly),
    ("external", Kind::Replaceable),
    ("locationbar", Kind::Replaceable),
    ("menubar", Kind::Replaceable),
    ("personalbar", Kind::Replaceable),
    ("scrollbars", Kind::Replaceable),
    ("statusbar", Kind::Replaceable),
    ("toolbar", Kind::Replaceable),
    ("visualViewport", Kind::Replaceable),
    ("performance", Kind::Replaceable),
];

/// The `[Replaceable]` numbers read from the window's viewport.
const METRICS: [&str; 13] = [
    "innerWidth", "innerHeight", "devicePixelRatio", "scrollX", "scrollY", "pageXOffset",
    "pageYOffset", "screenX", "screenLeft", "screenY", "screenTop", "outerWidth", "outerHeight",
];

/// The private slots holding [`VALUES`], shared by every window.
#[derive(Clone, Copy)]
pub(crate) struct Slots([Atom; VALUES.len()]);

impl Default for Slots {
    fn default() -> Self { Self([Atom::EMPTY; VALUES.len()]) }
}

impl Slots {
    pub(crate) fn new(vm: &mut Vm) -> Self {
        Self(VALUES.map(|(name, _)| vm.atoms.new_private(name.into())))
    }
    pub(crate) fn atoms(&self) -> &[Atom] { &self.0 }
}

/// The window of the current realm, which a Window member acts on when `this` is null or
/// undefined: `vm.global` is it only while the realm's own script runs.
pub(crate) fn realm_window(vm: &Vm, h: &WebHost) -> ObjId {
    crate::frame_proxy::own_window(vm, h)
}

/// The window `t` names for an attribute or operation of the Window interface: the
/// function's own when `t` is null or undefined, and a `TypeError` when `t` is no window.
/// With `same_origin`, another origin's window is a `SecurityError`.
pub(crate) fn receiver(cx: &mut JsContext, t: JsValue, same_origin: bool) -> JsResult<ObjId> {
    let (vm, h) = host_parts(cx)?;
    if same_origin {
        return crate::frame_proxy::require_same_origin_window(vm, h, t).map(|(_, window)| window);
    }
    if t.is_nullish() { return Ok(realm_window(vm, h)); }
    let Some(ctx) = crate::frame_proxy::resolve_window_ctx(vm, h, t) else {
        return Err(vm.type_error("Illegal invocation"));
    };
    // A window proxy names the window its context shows now.
    match t.as_obj().filter(|o| !h.frames.proxy_to_ctx.contains_key(o)) {
        Some(window) => Ok(window),
        None => crate::frame_proxy::context_window(vm, h, ctx).ok_or_else(|| vm.type_error("Illegal invocation")),
    }
}

/// The value of window attribute `name` of `window`, installed or still a data property.
pub(crate) fn value(vm: &mut Vm, h: &WebHost, window: ObjId, name: &str) -> Option<JsValue> {
    let key = vm.atoms.intern(name);
    let slot = VALUES.iter().position(|v| v.0 == name).map(|i| h.window_slots.0[i]);
    [Some(key), slot].into_iter().flatten().find_map(|key| match vm.get_own(window, key) {
        Some((SlotValue::Data(v), _)) => Some(v),
        _ => None,
    })
}

/// Sets what attribute `name` of `window` reads, installed or still a data property.
pub(crate) fn assign(vm: &mut Vm, h: &WebHost, window: ObjId, name: &str, value: JsValue) {
    let slot = VALUES.iter().position(|v| v.0 == name).map(|i| h.window_slots.0[i]);
    match slot.filter(|&slot| vm.get_own(window, slot).is_some()) {
        Some(slot) => { vm.define_value(window, slot, value, PropFlags::DEFAULT); }
        None => crate::js_host::field(vm, window, name, value),
    }
}

fn slot(cx: &mut JsContext, i: usize) -> JsResult<Atom> {
    with_host(cx, |_, h| Ok(h.window_slots.0[i]))
}

/// What an attribute that follows the frame tree or the document is now: `parent`, `top` and
/// `frameElement` end with the frame. `None` for the others, and for the page's own relations.
fn live_value(vm: &mut Vm, h: &mut WebHost, window: ObjId, name: &str) -> Option<JsValue> {
    use crate::frame_proxy as proxy;
    let frame = h.frames.by_window.get(&window).copied();
    if name == "originAgentCluster" {
        // A frame's stays when the frame goes.
        let doc = match frame { None => h.page.doc, Some(f) => h.frames.by_iframe.get(&f)?.doc };
        return Some(JsValue::from_bool(h.documents.policies.get(&doc)?.origin_keyed));
    }
    if !matches!(name, "parent" | "top" | "frameElement") || window == h.frames.root_global_or(vm) { return None; }
    let shown = frame.filter(|f| h.frames.by_iframe.get(f).is_some_and(|s| s.active)
        && h.frames.popups.get(f).map_or_else(|| h.is_in_active_doc(*f), |p| !p.closed));
    let Some(frame) = shown else { return Some(JsValue::NULL) };
    let caller = proxy::caller_context(vm, h);
    let parent = proxy::parent_context_of(h, Some(frame));
    Some(match name {
        "parent" => proxy::parent_value(vm, h, Some(frame), caller),
        "top" => proxy::top_value(vm, h, Some(frame), caller),
        _ if parent == Some(frame) || !proxy::contexts_same_origin_domain(h, caller, parent) => JsValue::NULL,
        _ => h.wrap_node(vm, frame),
    })
}

fn get_value<const I: usize>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let window = receiver(cx, t, true)?;
    // HTML Web Storage obtains a storage key at getter time, which fails for opaque origins.
    if matches!(VALUES[I].0, "localStorage" | "sessionStorage") {
        let (vm, h) = host_parts(cx)?;
        let frame = h.frames.by_window.get(&window).copied();
        if !matches!(crate::frame_proxy::context_origin(h, frame), Some(makepad_web_net::Origin::Tuple { .. })) {
            return Err(h.dom_exception(vm, "SecurityError", "The document's origin is opaque"));
        }
    }
    if let Some(value) = with_host(cx, |vm, h| Ok(live_value(vm, h, window, VALUES[I].0)))? { return Ok(value); }
    let key = slot(cx, I)?;
    let value = match cx.vm.get_own(window, key) { Some((SlotValue::Data(v), _)) => v, _ => JsValue::UNDEFINED };
    if value.as_obj() != Some(window) { return Ok(value); }
    // `window`, `self` and `frames` are the window's proxy to another window's script.
    let (vm, h) = host_parts(cx)?;
    if h.frames.by_window.is_empty() { return Ok(value); }
    let Some(ctx) = crate::frame_proxy::resolve_window_ctx(vm, h, value) else { return Ok(value) };
    let caller = crate::frame_proxy::caller_context(vm, h);
    Ok(crate::frame_proxy::window_ref_for(vm, h, ctx, caller).map_or(value, JsValue::from_obj))
}

/// `[Replaceable]`: `CreateDataPropertyOrThrow` on the receiver.
fn replace(cx: &mut JsContext, window: ObjId, name: &str, value: JsValue) -> JsResult<JsValue> {
    let key = cx.vm.atoms.intern(name);
    cx.create_data_property_or_throw(window, key, value)?;
    Ok(JsValue::UNDEFINED)
}

fn set_value<const I: usize>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let window = receiver(cx, t, true)?;
    let (name, kind) = VALUES[I];
    if kind != Kind::Text { return replace(cx, window, name, arg(a, 0)); }
    let text = cx.to_string(arg(a, 0))?.to_string();
    let key = slot(cx, I)?;
    let text = cx.vm.new_string(&text);
    cx.vm.define_value(window, key, text, PropFlags::DEFAULT);
    Ok(JsValue::UNDEFINED)
}

fn get_metric<const I: usize>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let window = JsValue::from_obj(receiver(cx, t, true)?);
    match METRICS[I] {
        name @ ("innerWidth" | "innerHeight" | "devicePixelRatio" | "scrollX" | "scrollY") =>
            crate::web_apis::window_metric(cx, window, name),
        name => crate::platform_js::metric(cx, name),
    }
}

fn set_metric<const I: usize>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let window = receiver(cx, t, true)?;
    replace(cx, window, METRICS[I], arg(a, 0))
}

fn get_length(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let window = JsValue::from_obj(receiver(cx, t, false)?);
    Ok(JsValue::number(with_host(cx, |vm, h| Ok(crate::html_interfaces::window_length(vm, h, window)))? as f64))
}

fn set_length(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let window = receiver(cx, t, true)?;
    replace(cx, window, "length", arg(a, 0))
}

fn get_closed(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let window = JsValue::from_obj(receiver(cx, t, false)?);
    crate::platform_js::window_closed(cx, window, a)
}

fn get_name(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let window = JsValue::from_obj(receiver(cx, t, true)?);
    crate::platform_js::window_name(cx, window, a)
}

fn set_name(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let window = JsValue::from_obj(receiver(cx, t, true)?);
    crate::platform_js::set_window_name(cx, window, a)
}

fn define(vm: &mut Vm, window: ObjId, name: &str, kind: Kind, get: NativeCallback, set: Option<NativeCallback>) {
    let key = vm.atoms.intern(name);
    let flags = PropFlags(match kind {
        Kind::Unforgeable => PropFlags::ENUMERABLE,
        _ => PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE,
    });
    vm.delete_own(window, key);
    let get = vm.new_native_fn(&format!("get {name}"), 0, get, false);
    vm.define_accessor(window, key, get, true, flags);
    if let Some(set) = set {
        let set = vm.new_native_fn(&format!("set {name}"), 1, set, false);
        vm.define_accessor(window, key, set, false, flags);
    }
}

macro_rules! each {
    ($f:ident, $($i:literal),*) => { [$($f::<$i> as NativeCallback),*] };
}

/// Puts the Window attributes on `window`, whose realm is the current one.
pub(crate) fn install(vm: &mut Vm, h: &WebHost, window: ObjId) {
    let get = each!(get_value, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25);
    let set = each!(set_value, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25);
    let worker = h.config.worker_scope.is_some();
    let target = if worker { h.bootstrap_root_proto("WorkerGlobalScope") } else { window };
    for (i, (name, kind)) in VALUES.into_iter().enumerate() {
        if worker && !matches!(name, "self" | "origin" | "navigator" | "isSecureContext" | "crossOriginIsolated" | "performance") { continue; }
        let kind = if worker && name == "self" { Kind::Readonly } else { kind };
        let key = vm.atoms.intern(name);
        let held = match vm.get_own(window, key) {
            Some((SlotValue::Data(v), _)) => v,
            // Already installed, or an accessor another installer owns.
            Some(_) => continue,
            None if kind == Kind::Text => vm.new_string(""),
            None => continue,
        };
        vm.define_value(window, h.window_slots.0[i], held, PropFlags::DEFAULT);
        let setter = matches!(kind, Kind::Replaceable | Kind::Text).then_some(set[i]);
        if worker { vm.delete_own(window, key); }
        define(vm, target, name, kind, get[i], setter);
        if !worker && name == "navigator" {
            // The legacy alias reads the same Navigator, but only the alias is replaceable.
            define(vm, window, "clientInformation", Kind::Replaceable, get[i], Some(|cx, t, a| {
                let window = receiver(cx, t, true)?;
                replace(cx, window, "clientInformation", arg(a, 0))
            }));
        }
    }
    // Keep the engine's microtask queue and validate the WebIDL receiver first.
    let key = vm.atoms.intern("queueMicrotask");
    vm.delete_own(window, key);
    crate::js_host::method(vm, target, "queueMicrotask", 1, |cx, t, a| {
        receiver(cx, t, true)?;
        let callback = arg(a, 0);
        if !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("Expected a microtask callback")); }
        let (enqueue, job) = with_host(cx, |vm, h| {
            let i = h.realm_intrinsics(vm);
            let job = vm.alloc_bound_fn(Some(vm.realm.function_proto), i.run_microtask, callback, Vec::new());
            Ok((i.queue_microtask, job))
        })?;
        cx.call(JsValue::from_obj(enqueue), JsValue::UNDEFINED, &[JsValue::from_obj(job)])
    });
    if worker { return; }
    let get = each!(get_metric, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12);
    let set = each!(set_metric, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12);
    for (i, name) in METRICS.into_iter().enumerate() {
        define(vm, window, name, Kind::Replaceable, get[i], Some(set[i]));
    }
    define(vm, window, "length", Kind::Replaceable, get_length, Some(set_length));
    define(vm, window, "name", Kind::Text, get_name, Some(set_name));
    // A window `window.open` made has a `closed` of its own.
    let closed = vm.atoms.intern("closed");
    if vm.get_own(window, closed).is_none() {
        define(vm, window, "closed", Kind::Readonly, get_closed, None);
    }
}
