#![forbid(unsafe_code)]

use super::*;
use crate::cssom_view_js::ScrollReceiver;
use crate::frame_proxy::require_same_origin_window;
use crate::js_host::{host_parts, own, prop};
use makepad_js::error::JsException;
use makepad_js::{Atom, PropFlags};

/// A `change` (or other event) listener of a `MediaQueryList`.
pub(crate) struct MediaListener {
    pub id: u64,
    pub kind: String,
    pub callback: ObjId,
    pub capture: bool,
    pub once: bool,
}

pub(crate) struct LiveMediaQuery {
    pub media: String,
    pub list: makepad_web_css::MediaQueryList,
    pub last_matches: bool,
    pub obj: ObjId,
    /// The `<iframe>` whose viewport the list is evaluated against; `None` for the page's.
    pub frame: Option<NodeId>,
    pub onchange: Option<ObjId>,
    /// The `onchange` handler keeps the place among the listeners it was first set at.
    pub onchange_at: usize,
    pub listeners: Vec<MediaListener>,
}
impl LiveMediaQuery {
    pub fn trace(&self,tr: &mut GcTracer) {
        tr.mark_obj(self.obj);
        for l in &self.listeners { tr.mark_obj(l.callback); }
        if let Some(f) = self.onchange { tr.mark_obj(f); }
    }

    fn remove(&mut self, i: usize) {
        self.listeners.remove(i);
        if i < self.onchange_at { self.onchange_at -= 1; }
    }
}

fn media_viewport(h: &WebHost, frame: Option<NodeId>) -> makepad_web_css::ViewportCtx {
    let size = frame.map_or(h.viewport, |id| frame_size(h, id));
    makepad_web_css::ViewportCtx { width:size.width,height:size.height,dpi:h.dpi,dark_mode:h.prefers_dark_in(frame) }
}

/// The viewport of an `<iframe>`'s document: its content box, nothing when it has no box.
fn frame_size(h: &WebHost, id: NodeId) -> makepad_web_types::Size {
    use makepad_web_types::Size;
    if h.frames.popups.contains_key(&id) { return h.frame_viewport_size(id); }
    h.holder_tree(id).and_then(|t| t.find(crate::tree_build::layout_id(id)))
        .map_or(Size::ZERO, |n| Size::new(n.content_box.width, n.content_box.height))
}

pub(super) fn install_window(vm: &mut Vm,h: &mut WebHost) {
    let win = vm.global;
    crate::window_find::install(vm);
    method(vm,win,"scrollTo",0,|cx,t,a| ScrollReceiver::Window(t).scroll(cx,a,false));
    method(vm,win,"scroll",0,|cx,t,a| ScrollReceiver::Window(t).scroll(cx,a,false));
    method(vm,win,"scrollBy",0,|cx,t,a| ScrollReceiver::Window(t).scroll(cx,a,true));
    method(vm,win,"requestResize",0,|cx,t,_| with_host(cx, |vm,h| {
        let (frame, _) = require_same_origin_window(vm, h, t)?;
        let doc = frame.and_then(|id| h.frames.by_iframe.get(&id)).map(|f| f.doc);
        doc.ok_or("NotAllowedError").and_then(|doc| crate::observers_js::request_resize_for_frame(h, doc))
            .map(|_| JsValue::UNDEFINED)
            .map_err(|name| h.dom_exception(vm, name, "requestResize() is not allowed on this window"))
    }));
    method(vm,win,"matchMedia",1,|cx,t,a| {
        if a.is_empty() { return Err(cx.vm.type_error("matchMedia requires 1 argument")); }
        let (frame, _) = with_host(cx, |vm, h| require_same_origin_window(vm, h, t))?;
        let text = cx.to_string(a[0])?.to_string();
        let list = makepad_web_css::parse_media_query_list(&makepad_web_css::tokenizer::tokenize(&text));
        let media = crate::cssom_js::media_queries(&text).join(", ");
        let (vm, h) = host_parts(cx)?;
        if frame.is_some() { h.ensure_layout_for_js(); }
        let last_matches = list.matches(&media_viewport(h, frame));
        let id = h.fresh_id();
        let value = h.alloc(vm,HostClass::MediaQueryList,id,vec![]);
        h.media_queries.insert(id,LiveMediaQuery { media,list,last_matches,obj:value.as_obj().unwrap(),
            frame,onchange:None,onchange_at:0,listeners:vec![] });
        Ok(value)
    });
    let proto = h.bootstrap_root_proto("MediaQueryList");
    for (name,cb) in [("matches", (|cx,t,_| query_prop(cx,t,"matches",None)) as NativeCallback),
        ("media", |cx,t,_| query_prop(cx,t,"media",None))] {
        accessor(vm,proto,name,Some(cb),None);
    }
    accessor(vm,proto,"onchange",Some(|cx,t,_| query_prop(cx,t,"onchange",None)),
        Some(|cx,t,a| query_prop(cx,t,"onchange",Some(arg(a,0)))));
    method(vm,proto,"addEventListener",2,|cx,t,a| query_listener(cx,t,a,true,false));
    method(vm,proto,"removeEventListener",2,|cx,t,a| query_listener(cx,t,a,false,false));
    method(vm,proto,"addListener",1,|cx,t,a| query_listener(cx,t,a,true,true));
    method(vm,proto,"removeListener",1,|cx,t,a| query_listener(cx,t,a,false,true));
    method(vm,proto,"dispatchEvent",1,|cx,t,a| {
        let event = arg(a,0);
        let id = with_host(cx,|vm,h| {
            let id = h.receiver_id(vm,t,HostClass::MediaQueryList)?;
            let eid = h.receiver_id(vm,event,HostClass::Event)?;
            let e = &h.live_events[&eid];
            if e.dispatching || !e.initialized {
                return Err(h.dom_exception(vm,"InvalidStateError","Event is uninitialized or already being dispatched"));
            }
            h.live_events.get_mut(&eid).unwrap().trusted = false;
            Ok(id)
        })?;
        dispatch_query(cx,id,event).map(JsValue::from_bool)
    });
    install_media_query_event(vm,h);
    // There is no window chrome to move or size: the requests are accepted and ignored.
    for name in ["resizeTo","resizeBy","moveTo","moveBy"] {
        method(vm,win,name,2,|cx,t,a| {
            with_host(cx, |vm, h| require_same_origin_window(vm, h, t))?;
            if a.len() < 2 { return Err(cx.vm.type_error("Expected two coordinates")); }
            Ok(JsValue::UNDEFINED)
        });
    }
    let crypto = vm.new_object();
    method(vm,crypto,"getRandomValues",1,random_values);
    method(vm,crypto,"randomUUID",0,random_uuid);
    // `[SameObject] readonly attribute Crypto crypto`: each window has its own, as for the
    // `navigator` objects, and the getter answers for its receiver.
    let slot = h.nav_slots.len();
    h.nav_slots.push(JsValue::from_obj(crypto));
    h.frames.crypto_slot = Some(slot);
    accessor(vm,vm.global,"crypto",Some(crypto_getter),None);
}

fn crypto_getter(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let slot = h.frames.crypto_slot.ok_or_else(|| vm.type_error("Illegal invocation"))?;
    let (frame, _) = require_same_origin_window(vm, h, t)?;
    let realm = if t.is_nullish() { vm.current_realm() } else { crate::frame_proxy::context_realm(h, frame) };
    let own = h.frames.isolated_realms.get(&realm).and_then(|r| r.nav_slots.get(slot).copied());
    Ok(own.unwrap_or(h.nav_slots[slot]))
}

/// `MediaQueryListEvent` (CSSOM View §4.2). The interface object is per page.
fn install_media_query_event(vm: &mut Vm, h: &mut WebHost) {
    let base = h.bootstrap_root_proto("Event");
    let proto = vm.alloc_ordinary(Some(base));
    let ctor = vm.new_native_fn("MediaQueryListEvent", 1, |cx,_,a| {
        let init = arg(a,1);
        let event = crate::events_js::construct_event(cx, a, "Event")?;
        cx.with_temp_roots(|cx| {
            cx.root(event);
            let (mut media, mut matches) = (None, false);
            if init.is_object() {
                let v = prop(cx, init, "matches")?;
                matches = cx.vm.truthy(v);
                let v = prop(cx, init, "media")?;
                if !v.is_undefined() { media = Some(cx.to_string(v)?.to_string()); }
            }
            let media = cx.vm.new_string(media.as_deref().unwrap_or(""));
            set_event_fields(cx.vm, event, media, matches);
            Ok(event)
        })
    }, true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    vm.define_tag(proto, "MediaQueryListEvent");
    let event_ctor = own(vm, base, "constructor").as_obj();
    vm.set_object_proto(ctor, event_ctor);
    accessor(vm, proto, "media", Some(|cx, t, _| event_field(cx, t, 0)), None);
    accessor(vm, proto, "matches", Some(|cx, t, _| event_field(cx, t, 1)), None);
    field(vm, vm.global, "MediaQueryListEvent", JsValue::from_obj(ctor));
    h.install_proto("MediaQueryListEvent", proto);
}

/// Keeps `media` and `matches` in the event's internal slots, where the prototype's getters read them.
fn set_event_fields(vm: &mut Vm, event: JsValue, media: JsValue, matches: bool) {
    let slots = vm.host_internal_mut(event.as_obj().unwrap()).expect("event host object");
    slots.clear();
    slots.extend([media, JsValue::from_bool(matches)]);
}

fn event_field(cx: &mut JsContext, t: JsValue, index: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    h.receiver_id(vm, t, HostClass::Event)?;
    let slots = t.as_obj().and_then(|o| vm.host_internal(o)).filter(|s| s.len() == 2);
    match slots.map(|s| s[index]) {
        Some(value) => Ok(value),
        None => Err(vm.type_error("Illegal invocation")),
    }
}

pub(crate) fn window_metric(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    use makepad_web_types::Size;
    let (vm, h) = host_parts(cx)?;
    let id = crate::frames::window_receiver_frame(vm, h, t);
    let metric = match key {
        "devicePixelRatio" => h.dpi,
        "scrollX" | "scrollY" => {
            let scroll = |h: &WebHost| match id.and_then(|id| h.frames.by_iframe.get(&id)) {
                Some(f) => (f.render.scroll, f.render.view.scroll_state.snapping.is_idle()),
                None => (h.paint_tree.viewport_scroll, h.page.scroll_state.snapping.is_idle()),
            };
            // A layout takes a scrolled viewport along with its contents; one at its start stays there.
            if !matches!(scroll(h), (makepad_web_types::Point::ZERO, true)) { h.ensure_layout_for_js(); }
            let p = scroll(h).0;
            if key == "scrollX" { p.x } else { p.y }
        }
        _ => {
            let size = if let Some(id) = id {
                h.ensure_layout_for_js();
                h.holder_tree(id).and_then(|t| t.find(crate::tree_build::layout_id(id))).map(|n| Size::new(n.content_box.width, n.content_box.height))
                    .or_else(|| h.frames.by_iframe.get(&id).map(|f| f.render.paint_tree.viewport).filter(|s| s.width > 0. && s.height > 0.))
                    .unwrap_or(Size::new(300., 150.))
            } else { h.viewport };
            if key == "innerWidth" { size.width } else { size.height }
        }
    };
    Ok(JsValue::number(f64::from(metric)))
}

/// `ScrollOptions.behavior`: `instant` and `smooth` decide, `auto` (`None`) leaves it to CSS.
pub(crate) fn smooth_scroll_requested(cx: &mut JsContext, options: JsValue) -> JsResult<Option<bool>> {
    let behavior = prop(cx, options, "behavior")?;
    if behavior.is_undefined() { return Ok(None); }
    match &*cx.to_string(behavior)? {
        "auto" => Ok(None), "instant" => Ok(Some(false)), "smooth" => Ok(Some(true)),
        _ => Err(cx.vm.type_error("Unknown scroll behavior")),
    }
}

fn query_prop(cx: &mut JsContext,t: JsValue,key: &str,set: Option<JsValue>) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm,t,HostClass::MediaQueryList)?;
    if key == "matches" {
        if h.media_queries[&id].frame.is_some() { h.ensure_layout_for_js(); } else { h.reconcile_dom(); }
        let q = &h.media_queries[&id];
        return Ok(JsValue::from_bool(q.list.matches(&media_viewport(h, q.frame))));
    }
    let q = h.media_queries.get_mut(&id).unwrap();
    if let Some(v) = set {
        let f = v.as_obj().filter(|_| vm.is_callable(v));
        if q.onchange.is_none() { q.onchange_at = q.listeners.len(); }
        q.onchange = f;
        return Ok(JsValue::UNDEFINED);
    }
    Ok(match key { "media" => vm.new_string(&q.media), _ => q.onchange.map_or(JsValue::NULL,JsValue::from_obj) })
}

/// `addEventListener` / `removeEventListener`, and the legacy `addListener` /
/// `removeListener` that are the same for `change` without capture.
fn query_listener(cx: &mut JsContext,t: JsValue,a: &[JsValue],add: bool,legacy: bool) -> JsResult<JsValue> {
    if a.len() < if legacy { 1 } else { 2 } { return Err(cx.vm.type_error("Missing event listener")); }
    let kind = if legacy { "change".to_owned() } else { cx.to_string(a[0])?.to_string() };
    let callback = arg(a,usize::from(!legacy));
    let options = if legacy { JsValue::UNDEFINED } else { arg(a,2) };
    let (capture, once) = if options.is_object() {
        let capture = prop(cx, options, "capture")?;
        let once = prop(cx, options, "once")?;
        (cx.vm.truthy(capture), cx.vm.truthy(once))
    } else { (cx.vm.truthy(options), false) };
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm,t,HostClass::MediaQueryList)?;
    let Some(callback) = callback.as_obj() else { return Ok(JsValue::UNDEFINED) };
    let found = h.media_queries[&id].listeners.iter()
        .position(|l| l.callback == callback && l.capture == capture && l.kind == kind);
    match (add, found) {
        (true, None) => {
            let listener_id = h.fresh_id();
            h.media_queries.get_mut(&id).unwrap().listeners
                .push(MediaListener { id: listener_id, kind, callback, capture, once });
        }
        (false, Some(i)) => h.media_queries.get_mut(&id).unwrap().remove(i),
        _ => {}
    }
    Ok(JsValue::UNDEFINED)
}

/// Dispatches `event` at the list `id`: capture listeners first, then the others in the
/// order added, `onchange` in its place. `false` when the event was canceled.
fn dispatch_query(cx: &mut JsContext, id: u64, event: JsValue) -> JsResult<bool> {
    let (eid, target, kind) = with_host(cx,|vm,h| {
        let eid = h.receiver_id(vm,event,HostClass::Event)?;
        let target = JsValue::from_obj(h.media_queries[&id].obj);
        let e = h.live_events.get_mut(&eid).unwrap();
        e.dispatching = true;
        e.target = target;
        e.current = target;
        Ok((eid, target, e.event.event_type.to_string()))
    })?;
    let mark = cx.root_mark(); cx.root(event); cx.root(target);
    let result = (|| {
        for capture in [true, false] {
            // `None` is the `onchange` handler.
            let listeners = with_host(cx,|_,h| {
                let q = &h.media_queries[&id];
                let mut order: Vec<Option<u64>> = q.listeners.iter()
                    .filter(|l| l.capture == capture && l.kind == kind)
                    .map(|l| Some(l.id)).collect();
                if !capture && kind == "change" && q.onchange.is_some() {
                    let before = q.listeners.iter().take(q.onchange_at).filter(|l| !l.capture && l.kind == "change").count();
                    order.insert(before.min(order.len()), None);
                }
                Ok(order)
            })?;
            for listener in listeners {
                let callback = with_host(cx,|_,h| {
                    let e = &h.live_events[&eid];
                    if e.stop_immediate || (!capture && e.event.propagation_stopped()) { return Ok(None); }
                    let Some(q) = h.media_queries.get_mut(&id) else { return Ok(None) };
                    let Some(listener_id) = listener else { return Ok(q.onchange) };
                    let Some(i) = q.listeners.iter().position(|l| l.id == listener_id) else { return Ok(None) };
                    let (callback, once) = (q.listeners[i].callback, q.listeners[i].once);
                    if once { q.remove(i); }
                    Ok(Some(callback))
                })?;
                let Some(callback) = callback else { continue };
                let callback = JsValue::from_obj(callback);
                let inner = cx.root_mark(); cx.root(callback);
                let called = if cx.vm.is_callable(callback) {
                    cx.call(callback, target, &[event])
                } else {
                    prop(cx, callback, "handleEvent").and_then(|method| {
                        if !cx.vm.is_callable(method) { return Err(cx.vm.type_error("handleEvent is not a function")); }
                        cx.call(method, callback, &[event])
                    })
                };
                let reported = match called {
                    Err(JsException::Thrown(e)) => {
                        cx.root(e);
                        // Reported to the global of the listener's own realm.
                        let win = with_host(cx,|vm,h| Ok(crate::frames_nav::listener_realm(vm, h, callback.as_obj().unwrap())
                            .map_or_else(|| h.frames.root_global_or(vm), |(_, w)| w)))?;
                        crate::events_extra::report_listener_exception(cx, Some(win), e)
                    }
                    r => r.map(|_| ()),
                };
                cx.root_reset(inner);
                reported?;
            }
        }
        Ok(())
    })();
    let allowed = with_host(cx,|_,h| {
        let e = h.live_events.get_mut(&eid).unwrap();
        e.finish_dispatch();
        e.target = target;
        Ok(!e.event.default_prevented())
    })?;
    cx.root_reset(mark);
    result.map(|()| allowed)
}

impl PageSession {
    pub(crate) fn notify_media(&mut self,events: &mut Events) {
        if self.host.media_queries.is_empty() { return; }
        // Only embedded documents derive their viewport from a layout
        // box. Let top-level listeners make their edits before layout.
        if self.host.media_queries.values().any(|q| q.frame.is_some()) {
            self.host.ensure_layout_for_js();
        } else {
            self.host.reconcile_dom();
        }
        // Ids rise with creation, so lists report in the order they were made.
        let mut changed = Vec::new();
        for (&id, q) in &self.host.media_queries {
            // A document whose `<iframe>` has left is not rendered, so its lists report nothing.
            if q.frame.is_some_and(|f| !self.host.is_in_active_doc(f)) { continue; }
            let matches = q.list.matches(&media_viewport(&self.host, q.frame));
            if matches != q.last_matches {
                changed.push(id);
            }
        }
        for id in &changed {
            let q = self.host.media_queries.get_mut(id).unwrap();
            q.last_matches = !q.last_matches;
        }
        let doc = self.document;
        for id in changed {
            // A previous callback can attach listeners to a later list.
            if !self.host.media_queries.get(&id).is_some_and(|q|
                q.onchange.is_some() || q.listeners.iter().any(|l| l.kind == "change")
            ) { continue; }
            if !self.run_js_task(events, |cx| {
                let Some((media, matches, frame)) = with_host(cx,|_,h| Ok(h.media_queries.get(&id)
                    .map(|q| (q.media.clone(), q.last_matches, q.frame))))? else { return Ok(()) };
                // The event is one of the list's own document's.
                crate::frames::with_frame(cx, frame.map(Some), |cx| {
                    let event = with_host(cx,|vm,h| {
                        let e = crate::events_js::LiveEvent::new("change",false,false,JsValue::NULL);
                        let (_,event) = h.new_event(vm,"MediaQueryListEvent",e);
                        Ok(event)
                    })?;
                    cx.root(event);
                    let media = cx.vm.new_string(&media);
                    set_event_fields(cx.vm, event, media, matches);
                    dispatch_query(cx, id, event)
                }).map(|_| ())
            }) { break; }
            self.after_turn(events);
            if self.document != doc { break; }
        }
    }
}

#[cfg(unix)]
pub(crate) fn system_random(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}

// Native hosts supply the platform's bulk OS RNG. Standalone runtimes on other
// targets can still use web-net's OS-generated blob UUIDs. Skip both bytes
// containing fixed version/variant bits when extracting entropy.
#[cfg(not(unix))]
pub(crate) fn system_random(buf: &mut [u8]) -> std::io::Result<()> {
    use makepad_web_net::BlobRegistry;
    let origin = Origin::Opaque(0);
    for chunk in buf.chunks_mut(14) {
        let url = BlobRegistry::default().register(&origin,"",vec![]).map_err(std::io::Error::other)?;
        let id = url.path().rsplit('/').next().unwrap_or("").replace('-', "");
        let bytes = u128::from_str_radix(&id,16).map_err(std::io::Error::other)?.to_be_bytes();
        for (out,byte) in chunk.iter_mut().zip(bytes[..6].iter().chain(&bytes[7..8]).chain(&bytes[9..])) {
            *out = *byte;
        }
    }
    Ok(())
}

fn random_values(cx: &mut JsContext,_: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    use makepad_js::object::TypedArrayKind::{BigInt64,BigUint64,Int16,Int32,Int8,Uint16,Uint32,Uint8,Uint8Clamped};
    let value = arg(a,0);
    let (vm, h) = host_parts(cx)?;
    // The integer kinds are named, so a float view of any width is refused (Web Crypto §10.1.1).
    let obj = value.as_obj();
    let (buffer, start, len) = match obj.and_then(|o| vm.typed_array_info(o)) {
        Some(view) if matches!(view.kind, Int8|Uint8|Uint8Clamped|Int16|Uint16|Int32|Uint32|BigInt64|BigUint64) =>
            (view.buffer, view.byte_offset, view.len.saturating_mul(view.kind.elem_size())),
        Some(_) => return Err(h.dom_exception(vm,"TypeMismatchError","Expected an integer TypedArray")),
        None if obj.is_some_and(|o| vm.data_view_info(o).is_some()) =>
            return Err(h.dom_exception(vm,"TypeMismatchError","Expected an integer TypedArray")),
        _ => return Err(vm.type_error("Expected an integer TypedArray")),
    };
    if len > 65_536 { return Err(h.dom_exception(vm,"QuotaExceededError","Random byte quota exceeded")); }
    let Some(data) = vm.array_buffer_bytes_mut(buffer) else {
        return Err(vm.type_error("Detached, immutable or shared buffer"));
    };
    let bytes = data.get_mut(start..start.saturating_add(len)).ok_or_else(|| std::io::Error::other("Invalid view"));
    if bytes.and_then(h.config.random_bytes).is_err() { return Err(h.dom_exception(vm,"OperationError","OS randomness unavailable")); }
    Ok(value)
}
fn random_uuid(cx: &mut JsContext,_: JsValue,_: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let mut bytes = [0;16];
    (h.config.random_bytes)(&mut bytes).map_err(|_| h.dom_exception(vm,"OperationError","OS randomness unavailable"))?;
    bytes[6] = 0x40 | (bytes[6] & 15); bytes[8] = 0x80 | (bytes[8] & 63);
    let digits = format!("{:032x}",u128::from_be_bytes(bytes));
    Ok(vm.new_string(&format!("{}-{}-{}-{}-{}",&digits[..8],&digits[8..12],&digits[12..16],&digits[16..20],&digits[20..])))
}
