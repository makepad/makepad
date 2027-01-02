//! `OffscreenCanvas` (HTML §4.12.5.3) and the `ImageBitmap`s that cross realms.
//!
//! An `OffscreenCanvas` is an `EventTarget` whose token names its surface: a detached `<canvas>`
//! with the same Canvas2D, WebGL and WebGPU backing as a document canvas, or, after
//! `canvas.transferControlToOffscreen()`, that placeholder canvas itself, so what the offscreen
//! context draws is what the document shows. A context made through it reports the
//! `OffscreenCanvas` as its `canvas`, and its context events fire there.
//!
//! A transferred `OffscreenCanvas` arrives as a new one of its size; the old one is detached.
//! A bound worker sends its presentation leases to the original placeholder.
//!
//! An `ImageBitmap` is cloned over the wire as its pixels; one in the transfer list is closed in
//! the sending realm once the whole message serialized.
#![forbid(unsafe_code)]

use crate::blob_js::BlobData;
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, internal, method, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, new_proto};
use crate::webcodecs_js::{canvas_dimension, canvas_frame, new_bitmap, resource_id, wrap, Entry};
use crate::webcodecs_media::Frame;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::object::SlotValue;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_dom::NodeId;
use crate::{PageSession, ResourceOp, RuntimeEvent, WakeFn};
use makepad_web_types::CanvasHandle;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// One pending frame between the producer and the document. The other
/// swapchain slots may still belong to previous compositor submissions.
struct OffscreenPlaceholderBridge {
    key: u64,
    receiver: makepad_lock_free::Consumer<ResourceOp>,
    signals: Arc<Signals>,
}

struct Signals {
    document: Option<WakeFn>,
    worker: OnceLock<WakeFn>,
    waiting: AtomicBool,
}

struct WorkerCanvas {
    sender: makepad_lock_free::Producer<ResourceOp>,
    signals: Weak<Signals>,
    pending: Option<ResourceOp>,
}

/// Only transferring ownership visits this registry. Presentation moves
/// complete resources (including the broker guard) over the SPSC ring.
fn transfers() -> &'static Mutex<HashMap<u64, Option<WorkerCanvas>>> {
    static TRANSFERS: OnceLock<Mutex<HashMap<u64, Option<WorkerCanvas>>>> = OnceLock::new();
    TRANSFERS.get_or_init(Default::default)
}

impl Drop for OffscreenPlaceholderBridge {
    fn drop(&mut self) {
        transfers().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
        drop(self.receiver.pop());
        if let Some(wake) = self.signals.worker.get() { wake(); }
    }
}

impl WorkerCanvas {
    fn flush(&mut self) {
        let Some(frame) = self.pending.take() else { return };
        let Some(signals) = self.signals.upgrade() else { return };
        // Arm before trying the slot, so a concurrent drain cannot miss us.
        signals.waiting.store(true, Ordering::Release);
        match self.sender.push(frame) {
            Ok(()) => {
                signals.waiting.store(false, Ordering::Release);
                if let Some(wake) = &signals.document { wake(); }
            }
            Err(frame) => self.pending = Some(frame),
        }
    }
}

#[derive(Default)]
pub(crate) struct Placeholders {
    documents: HashMap<NodeId, OffscreenPlaceholderBridge>,
    workers: HashMap<NodeId, WorkerCanvas>,
}

impl Placeholders {
    pub fn release(&mut self, node: NodeId) -> bool {
        self.workers.remove(&node);
        self.documents.remove(&node).is_some()
    }

    pub fn has_worker(&self, node: NodeId) -> bool { self.workers.contains_key(&node) }

    pub fn has_bound_canvases(&self) -> bool { !self.workers.is_empty() || !self.documents.is_empty() }

    pub fn submit(&mut self, node: NodeId, frame: ResourceOp, events: &mut crate::session::Events) {
        if let Some(worker) = self.workers.get_mut(&node) {
            // Supersede only the worker's own unconsumed frame.
            worker.pending = Some(frame);
        } else {
            events.push(RuntimeEvent::Resource(frame));
        }
    }
}

impl WebHost {
    /// Mint a single-use, opaque in-process transfer capability. The worker
    /// never chooses the canvas handle to which the document presents.
    pub(crate) fn placeholder_bridge(&mut self, node: NodeId) -> Option<u64> {
        if let Some(bridge) = self.gpu3d.offscreen.documents.get(&node) { return Some(bridge.key); }
        if !self.page.pictures.placeholder_sizes.contains_key(&node)
            || self.canvases.contains_key(&node) || self.gpu3d.has_context(node) { return None; }
        let mut bytes = [0; 8];
        (self.config.random_bytes)(&mut bytes).ok()?;
        let key = u64::from_ne_bytes(bytes);
        let signals = Arc::new(Signals {
            document: self.config.wake.clone(), worker: OnceLock::new(), waiting: AtomicBool::new(false),
        });
        let (sender, receiver) = makepad_lock_free::ring(1);
        {
            let mut registry = transfers().lock().unwrap_or_else(|e| e.into_inner());
            if key == 0 || registry.contains_key(&key) { return None; }
            registry.insert(key, Some(WorkerCanvas { sender, signals: Arc::downgrade(&signals), pending: None }));
        }
        self.gpu3d.offscreen.documents.insert(node, OffscreenPlaceholderBridge { key, receiver, signals });
        self.page.pictures.canvases.insert(node, CanvasHandle(u64::from(node.0.get())));
        self.mark_layout_dirty_for(self.owner_document(node));
        Some(key)
    }

    pub(crate) fn bind_placeholder(&mut self, node: NodeId, key: u64) -> bool {
        if self.page.dom.element_data(node).is_none_or(|e| !e.is_html("canvas"))
            || self.canvases.contains_key(&node) || self.gpu3d.has_context(node)
            || self.gpu3d.offscreen.has_worker(node) { return false; }
        let Some(worker) = transfers().lock().unwrap_or_else(|e| e.into_inner()).get_mut(&key).and_then(Option::take)
            else { return false };
        let Some(signals) = worker.signals.upgrade() else { return false };
        if let Some(wake) = &self.config.wake { let _ = signals.worker.set(wake.clone()); }
        self.gpu3d.offscreen.workers.insert(node, worker);
        true
    }

    pub(crate) fn flush_placeholders(&mut self, events: &mut crate::session::Events) {
        self.gpu3d.offscreen.workers.retain(|_, worker| {
            worker.flush();
            worker.signals.strong_count() > 0
        });
        let mut changed = Vec::new();
        for (&node, bridge) in &mut self.gpu3d.offscreen.documents {
            let Some(mut frame) = bridge.receiver.pop() else { continue };
            if bridge.signals.waiting.swap(false, Ordering::AcqRel) {
                if let Some(wake) = bridge.signals.worker.get() { wake(); }
            }
            let (handle, size) = match &mut frame {
                ResourceOp::PutCanvasGpu { handle, surface } => (handle, (surface.width, surface.height)),
                ResourceOp::PutCanvasRgba { handle, width, height, .. } => (handle, (*width, *height)),
                ResourceOp::RemoveCanvas { handle } => (handle, (0, 0)),
                _ => continue,
            };
            *handle = CanvasHandle(u64::from(node.0.get()));
            if self.page.pictures.placeholder_sizes.insert(node, size) != Some(size) {
                changed.push(node);
            }
            events.push(RuntimeEvent::Resource(frame));
        }
        if !changed.is_empty() {
            for node in changed { self.mark_layout_dirty_for(self.owner_document(node)); }
            if let Some(wake) = &self.config.wake { wake(); }
        }
    }
}

impl PageSession {
    /// Gives an in-process worker the single-use endpoint for an element
    /// after `transferControlToOffscreen()`, before either side gets a context.
    pub fn offscreen_placeholder_bridge(&mut self, node: NodeId) -> Option<u64> {
        self.host.placeholder_bridge(node)
    }

    /// Connects a worker's receiving canvas to a transferred endpoint.
    pub fn bind_offscreen_placeholder(&mut self, node: NodeId, key: u64) -> bool {
        self.host.bind_placeholder(node, key)
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let p = crate::messaging_js::define_constructor(vm, h, "OffscreenCanvas", "EventTarget", 2, |cx, _, a| {
        let proto = new_proto(cx, "OffscreenCanvas")?;
        let w = canvas_dimension(cx, arg(a, 0))?;
        let height = canvas_dimension(cx, arg(a, 1))?;
        with_host(cx, |vm, h| create(vm, h, proto, w, height))
    });
    crate::events_js::event_handlers!(vm, p; "contextlost", "contextrestored");
    accessor(vm, p, "width", Some(|cx, t, _| side(cx, t, "width", None)), Some(|cx, t, a| side(cx, t, "width", Some(arg(a, 0)))));
    accessor(vm, p, "height", Some(|cx, t, _| side(cx, t, "height", None)), Some(|cx, t, a| side(cx, t, "height", Some(arg(a, 0)))));
    method(vm, p, "getContext", 1, |cx, t, a| {
        // A detached canvas is refused only after the options are converted.
        let canvas = with_host(cx, |vm, h| token(vm, h, t).map(|t| internal(vm, t.1, 0))
            .ok_or_else(|| vm.type_error("Expected OffscreenCanvas")))?;
        // The context id is an IDL enum here, unlike `HTMLCanvasElement.getContext()`.
        if a.is_empty() { return Err(cx.vm.type_error("getContext requires a context type")); }
        let kind = cx.to_string(a[0])?;
        if !["2d", "bitmaprenderer", "webgl", "webgl2", "webgpu"].contains(&&*kind) {
            return Err(cx.vm.type_error("Unknown context type"));
        }
        let get = with_host(cx, |_, h| {
            h.sub.codecs.offscreen_call = Some(t);
            Ok(h.sub.codecs.canvas_context.unwrap())
        })?;
        let context = cx.call(JsValue::from_obj(get), canvas, a);
        with_host(cx, |_, h| { h.sub.codecs.offscreen_call = None; Ok(()) })?;
        context
    });
    method(vm, p, "transferToImageBitmap", 0, |cx, t, _| {
        let canvas = surface_of(cx, t)?;
        let n = with_dom_node(cx, canvas, |vm, h, n| {
            if !h.canvases.contains_key(&n) && !h.gpu3d.has_context(n) {
                return Err(h.dom_exception(vm, "InvalidStateError", "Transferring requires a rendering context"));
            }
            if h.canvases.get(&n).is_some_and(|s| s.has_open_layers()) {
                return Err(h.dom_exception(vm, "InvalidStateError", "The canvas has open layers"));
            }
            Ok(n)
        })?;
        let (frame, clean) = canvas_frame(cx, canvas)?;
        let (vm, h) = host_parts(cx)?;
        crate::gpu_bridge::clear_drawing_buffer(h, n);
        if let Some(surface) = h.canvases.get_mut(&n) {
            surface.clear_bitmap();
            surface.origin_clean = true;
        }
        Ok(new_bitmap(vm, h, frame, clean, false))
    });
    method(vm, p, "convertToBlob", 0, |cx, t, a| {
        let promise = Capability::new(cx)?;
        let blob = convert_to_blob(cx, t, arg(a, 0));
        promise.settle(cx, blob)
    });
    method(vm, h.bootstrap_root_proto("HTMLCanvasElement"), "transferControlToOffscreen", 0, |cx, t, _| {
        let (vm, h, n) = node_parts(cx, t)?;
        if h.page.dom.element_data(n).is_none_or(|e| !e.is_html("canvas")) { return Err(vm.type_error("Expected canvas")); }
        if h.canvases.contains_key(&n) || h.gpu3d.has_context(n) || h.page.pictures.placeholder_sizes.contains_key(&n) {
            return Err(h.dom_exception(vm, "InvalidStateError", "The canvas has a rendering context or was already transferred"));
        }
        let size = crate::canvas2d::canvas_attribute_dimensions(h.page.dom.element_data(n).unwrap());
        h.page.pictures.placeholder_sizes.insert(n, size);
        let proto = h.proto(vm, "OffscreenCanvas");
        Ok(new_offscreen(vm, h, proto, t))
    });
    install_context_interface(vm, h);
}

/// A new `OffscreenCanvas` over a detached `<canvas>` of its own.
pub(crate) fn create(vm: &mut Vm, h: &mut WebHost, proto: ObjId, w: u32, height: u32) -> JsResult<JsValue> {
    crate::dom_bindings::reserve(vm, h, 1)?;
    let n = h.page.dom.create_element(makepad_web_dom::Namespace::Html, "canvas");
    h.page.dom.set_attr(n, "width", &w.to_string());
    h.page.dom.set_attr(n, "height", &height.to_string());
    // The calling script's document (a frame's own) owns it: its origin decides.
    let doc = crate::frames_nav::caller_doc(vm, h).unwrap_or(h.page.doc);
    h.set_owner(n, doc);
    // `ctx.lang = "inherit"` reads the document's language as it was at creation.
    let lang = h.page.dom.document_element(doc).and_then(|e| h.page.dom.element_data(e)?.attr("lang").map(str::to_string));
    if let Some(lang) = lang { h.page.dom.set_attr(n, "lang", &lang); }
    h.detached_roots.insert(n);
    let surface = h.wrap_node(vm, n);
    Ok(new_offscreen(vm, h, proto, surface))
}

/// `OffscreenCanvasRenderingContext2D`: its own interface object, with its own copies of the
/// members the element's context has when this runs.
fn install_context_interface(vm: &mut Vm, h: &mut WebHost) {
    let proto = define_interface(vm, h, "OffscreenCanvasRenderingContext2D", "", crate::messaging_js::illegal);
    let element = h.bootstrap_root_proto("CanvasRenderingContext2D");
    for key in vm.own_keys(element) {
        if vm.get_own(proto, key).is_some() { continue; }
        let Some((slot, flags)) = vm.get_own(element, key) else { continue };
        // Each interface's operations and accessors are distinct function objects.
        let own = |vm: &mut Vm, f: ObjId| vm.clone_native_fn_in_current_realm(f).unwrap_or(f);
        match slot {
            SlotValue::Data(value) => {
                let value = value.as_obj().map_or(value, |f| JsValue::from_obj(own(vm, f)));
                vm.define_value(proto, key, value, flags);
            }
            SlotValue::Accessor { get, set } => {
                if let Some(get) = get { let get = own(vm, get); vm.define_accessor(proto, key, get, true, flags); }
                if let Some(set) = set { let set = own(vm, set); vm.define_accessor(proto, key, set, false, flags); }
            }
        }
    }
}

fn convert_to_blob(cx: &mut JsContext, t: JsValue, options: JsValue) -> JsResult<JsValue> {
    let canvas = surface_of(cx, t)?;
    let (mut mime, mut quality) = (String::new(), None);
    if !options.is_undefined() && !options.is_null() {
        if !options.is_object() { return Err(cx.vm.type_error("Expected an options object")); }
        let v = cx.get_named(options, "type")?;
        if !v.is_undefined() { mime = cx.to_string(v)?.to_ascii_lowercase(); }
        let v = cx.get_named(options, "quality")?;
        if !v.is_undefined() { quality = Some(cx.to_number(v)?); }
    }
    let (vm, h, n) = node_parts(cx, canvas)?;
    canvas_blob(vm, h, n, &mime, quality)?.ok_or_else(|| h.dom_exception(vm, "IndexSizeError", "The canvas has no pixels"))
}

/// Canvas `n`'s bitmap as a `Blob` of the current realm: a JPEG when `mime` asks for one, else
/// a PNG. `None` for a canvas without pixels; a tainted one throws `SecurityError`.
pub(crate) fn canvas_blob(vm: &mut Vm, h: &mut WebHost, n: NodeId, mime: &str, quality: Option<f64>) -> JsResult<Option<JsValue>> {
    if h.canvases.get(&n).is_some_and(|s| s.has_open_layers()) {
        return Err(h.dom_exception(vm, "InvalidStateError", "The canvas has open layers"));
    }
    if !crate::gpu_bridge::canvas_origin_clean(h, n) {
        return Err(h.dom_exception(vm, "SecurityError", "Tainted canvases may not be exported."));
    }
    let data = h.page.dom.element_data(n).filter(|e| e.is_html("canvas")).ok_or_else(|| vm.type_error("Expected canvas"))?;
    let (w, height) = backing_dimensions(&h.page.pictures, n, data);
    if w == 0 || height == 0 { return Ok(None); }
    let (w, height, pixels) = if let Some(s) = h.canvases.get(&n) {
        (s.width, s.height, s.srgb8().into_owned())
    } else if let Some(read) = crate::gpu_bridge::readback(h, n) {
        read
    } else {
        (w, height, vec![0; w as usize * height as usize * 4])
    };
    // A context over the page's bitmap budget has no pixels.
    if w == 0 || height == 0 { return Ok(None); }
    let jpeg = (mime == "image/jpeg").then(|| {
        // JPEG has no alpha: the pixels go onto black.
        let mut flat = pixels.clone();
        for p in flat.chunks_exact_mut(4) {
            for i in 0..3 { p[i] = ((u32::from(p[i]) * u32::from(p[3]) + 127) / 255) as u8; }
        }
        let quality = quality.filter(|q| (0. ..=1.).contains(q)).unwrap_or(0.92);
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, (quality * 100.).round().max(1.) as u8)
            .encode(&flat, w as u16, height as u16, jpeg_encoder::ColorType::Rgba)
            .ok().map(|_| out)
    }).flatten();
    let (bytes, mime) = match jpeg {
        Some(bytes) => (bytes, "image/jpeg"),
        None => (h.canvases.get(&n).map_or_else(|| crate::gpu_bridge::encode_png(w, height, &pixels),
            crate::elem_bindings::encode_surface_png), "image/png"),
    };
    vm.check_alloc(bytes.len())?;
    let blob = BlobData::new(bytes, mime);
    let id = h.fresh_id();
    h.host_blobs.insert(id, blob);
    let proto = h.proto(vm, "Blob");
    Ok(Some(h.alloc_with_proto(vm, HostClass::Blob, proto, id, vec![])))
}

fn new_offscreen(vm: &mut Vm, h: &mut WebHost, proto: ObjId, surface: JsValue) -> JsValue {
    let token = wrap(vm, h, vm.realm.object_proto, Entry::Offscreen(false), vec![surface]);
    vm.temp_roots.push(token);
    let tid = h.fresh_id();
    h.host_event_targets.insert(tid, Vec::new());
    let canvas = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, tid, vec![token]);
    vm.temp_roots.pop();
    canvas
}

/// The token of `OffscreenCanvas` `t` and whether it is detached; `None` for anything else.
fn token(vm: &Vm, h: &WebHost, t: JsValue) -> Option<(u64, JsValue, bool)> {
    h.try_id(vm, t, HostClass::EventTargetObj)?;
    let token = internal(vm, t, 0);
    let id = resource_id(vm, h, token)?;
    match h.sub.codecs.entries.get(&id)? {
        Entry::Offscreen(detached) => Some((id, token, *detached)),
        _ => None,
    }
}

/// The `<canvas>` wrapper an `OffscreenCanvas` draws into; `None` for anything else, and for
/// a detached one.
pub(crate) fn surface(vm: &Vm, h: &WebHost, t: JsValue) -> Option<JsValue> {
    token(vm, h, t).filter(|t| !t.2).map(|t| internal(vm, t.1, 0))
}

/// Whether `t` is an `OffscreenCanvas` that was transferred away.
pub(crate) fn detached(vm: &Vm, h: &WebHost, t: JsValue) -> bool {
    token(vm, h, t).is_some_and(|t| t.2)
}

/// The size of canvas `n`'s bitmap: its attributes', or for a placeholder the size its
/// `OffscreenCanvas` set.
pub(crate) fn backing_dimensions(pictures: &crate::tree_build::Pictures, n: NodeId, data: &makepad_web_dom::ElementData) -> (u32, u32) {
    match pictures.placeholder_sizes.get(&n) {
        Some(&size) => crate::canvas2d::bounded_dimensions(size),
        None => crate::canvas2d::canvas_dimensions(data),
    }
}

/// What a transfer of `t` moves: the size of an attached `OffscreenCanvas` without a context,
/// or the exception it throws; `None` for anything else.
pub(crate) fn transferable(vm: &Vm, h: &WebHost, t: JsValue) -> Option<Result<(u32, u32), &'static str>> {
    let (_, _, detached) = token(vm, h, t)?;
    if detached { return Some(Err("DataCloneError")); }
    let n = canvas_node(vm, h, t)?;
    if h.canvases.contains_key(&n) || h.gpu3d.has_context(n) { return Some(Err("InvalidStateError")); }
    let data = h.page.dom.element_data(n)?;
    Some(Ok(h.page.pictures.placeholder_sizes.get(&n).copied()
        .unwrap_or_else(|| crate::canvas2d::canvas_attribute_dimensions(data))))
}

/// Detaches a transferred `OffscreenCanvas` in the realm that sent it.
pub(crate) fn detach(vm: &Vm, h: &mut WebHost, t: JsValue) {
    let Some((id, token, _)) = token(vm, h, t) else { return };
    let node = h.try_id(vm, internal(vm, token, 0), HostClass::Node).and_then(|id| std::num::NonZeroU32::new(id as u32)).map(NodeId);
    if node.is_some_and(|n| h.page.pictures.placeholder_sizes.contains_key(&n) && !h.gpu3d.offscreen.documents.contains_key(&n)) {
        h.console(2, "OffscreenCanvas: frames drawn after a transfer are not shown on the placeholder canvas".into());
    }
    h.sub.codecs.entries.insert(id, Entry::Offscreen(true));
}

pub(crate) fn canvas_node(vm: &Vm, h: &WebHost, t: JsValue) -> Option<NodeId> {
    h.try_id(vm, surface(vm, h, t)?, HostClass::Node).and_then(|id| std::num::NonZeroU32::new(id as u32)).map(NodeId)
}

/// Whether script may not size or get a context from canvas `n` itself: its control went to an
/// `OffscreenCanvas`, and this call does not come through that one.
pub(crate) fn placeholder_locked(h: &WebHost, n: NodeId) -> bool {
    h.page.pictures.placeholder_sizes.contains_key(&n) && h.sub.codecs.offscreen_call.is_none()
}

fn surface_of(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    if detached(vm, h, t) {
        return Err(h.dom_exception(vm, "InvalidStateError", "The OffscreenCanvas was transferred"));
    }
    surface(vm, h, t).ok_or_else(|| vm.type_error("Expected OffscreenCanvas"))
}

fn side(cx: &mut JsContext, t: JsValue, key: &str, set: Option<JsValue>) -> JsResult<JsValue> {
    // A detached one has no size.
    if set.is_none() && with_host(cx, |vm, h| Ok(detached(vm, h, t)))? { return Ok(JsValue::number(0.)); }
    let canvas = surface_of(cx, t)?;
    let value = set.map(|v| canvas_dimension(cx, v)).transpose()?;
    let (_, h, n) = node_parts(cx, canvas)?;
    if let Some(v) = value {
        if let Some(size) = h.page.pictures.placeholder_sizes.get_mut(&n) {
            let side = if key == "width" { &mut size.0 } else { &mut size.1 };
            if *side != v {
                *side = v;
                // setAttribute can already have written this value without sizing the placeholder.
                crate::media_js::relayout_picture_box(h, n);
            }
        }
        h.page.dom.set_attr(n, key, &v.to_string());
        h.sub.codecs.offscreen_call = Some(t);
        crate::elem_bindings::changed(h, n, key);
        h.sub.codecs.offscreen_call = None;
    }
    let (w, height) = h.page.pictures.placeholder_sizes.get(&n).copied()
        .unwrap_or_else(|| crate::canvas2d::canvas_attribute_dimensions(h.page.dom.element_data(n).unwrap()));
    Ok(JsValue::number(if key == "width" { w } else { height } as f64))
}

/// An `ImageBitmap`'s pixels as the wire carries them: size, RGBA and whether premultiplied.
pub(crate) type BitmapPixels = (usize, usize, Arc<Vec<u8>>, bool);

/// Whether `v` is an `ImageBitmap` that still holds its pixels; `None` for anything else.
pub(crate) fn bitmap_open(vm: &Vm, h: &WebHost, v: JsValue) -> Option<bool> {
    match h.sub.codecs.entries.get(&resource_id(vm, h, v)?)? {
        Entry::Bitmap(f) => Some(f.is_some()),
        _ => None,
    }
}

/// The pixels of `ImageBitmap` `v` for a structured clone, or why it cannot be cloned; `None`
/// when `v` is no `ImageBitmap`.
pub(crate) fn bitmap_pixels(vm: &Vm, h: &WebHost, v: JsValue) -> Option<Result<BitmapPixels, &'static str>> {
    let id = resource_id(vm, h, v)?;
    let Entry::Bitmap(frame) = h.sub.codecs.entries.get(&id)? else { return None };
    let Some(f) = frame else { return Some(Err("The ImageBitmap is detached")) };
    if !crate::webcodecs_js::bitmap_clean(h, id) { return Some(Err("The ImageBitmap is not origin-clean")); }
    Some(match f.visible_rgba(vm.budget.max_heap_bytes) {
        Ok(px) => Ok((f.visible.w, f.visible.h, Arc::new(px), crate::webcodecs_js::bitmap_premultiplied(vm, h, v) == Some(true))),
        Err(_) => Err("The ImageBitmap is too large to clone"),
    })
}

/// Closes a transferred `ImageBitmap` in the realm that sent it.
pub(crate) fn detach_bitmap(vm: &Vm, h: &mut WebHost, v: JsValue) {
    if let Some(id) = resource_id(vm, h, v) { h.sub.codecs.close_bitmap(id); }
}

/// A new `ImageBitmap` of cloned pixels; `None` where the realm has no `ImageBitmap`.
pub(crate) fn bitmap_from_pixels(vm: &mut Vm, h: &mut WebHost, (w, height, rgba, premultiplied): BitmapPixels) -> Option<JsValue> {
    h.sub.codecs.entries_ready().then(|| new_bitmap(vm, h, Frame::rgba(w, height, rgba, 0., None), true, premultiplied))
}
