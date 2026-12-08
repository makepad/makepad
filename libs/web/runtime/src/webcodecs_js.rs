//! Realm-owned WebCodecs handles and a serial codec worker. The private message port
//! wakes the ordinary event loop only when work completes. JS never waits on the worker.
#![forbid(unsafe_code)]

use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, internal, method, own, with_host, HostClass, WebHost};
use crate::messaging_js::{adopt_port, define_interface, dyn_id, new_proto, take_ports};
use crate::structured_wire::{PortId, WirePayload, WireValue};
use crate::transform_stream_js::promise;
use crate::webcodecs_codecs::{self as codecs, Codec, Kind};
use crate::webcodecs_image::{self as image, Image, Picture};
use crate::webcodecs_media::{self as media, Frame, Media};
use crate::{PortEnvelope, PortHub};
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsException, JsValue, ObjId, ObjectKind};
use std::collections::{HashMap, VecDeque};
use std::sync::{mpsc, Arc};

pub(super) enum Entry {
    Media(Media),
    Codec(Codec),
    Image(Image),
    ImageLink,
    Offscreen,
    Bitmap(Option<media::Frame>),
}
pub(super) enum Output {
    Media(Vec<Media>, Option<Config>),
    Picture(Picture),
}
pub(super) type ResultData = Result<Output, String>;
type Job = Box<dyn FnOnce() -> ResultData + Send>;
#[derive(Clone, Copy)]
pub(super) enum Notice {
    Process,
    Configure,
    Drain,
    Flush(Capability),
    Unsupported,
    Image,
}

struct Pending {
    owner: JsValue,
    notice: Notice,
    job: Job,
}

struct Worker {
    tx: mpsc::SyncSender<Job>,
    rx: mpsc::Receiver<ResultData>,
    hub: Arc<PortHub>,
    port: PortId,
    busy: bool,
    failed: bool,
    active: Option<(JsValue, Notice)>,
    waiting: VecDeque<Pending>,
}

impl Worker {
    fn dispatch(&mut self) -> Option<JsValue> {
        if self.busy {
            return None;
        }
        let task = self.waiting.pop_front()?;
        let owner = task.owner;
        let notice = task.notice;
        match self.tx.try_send(task.job) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.failed = true;
                signal(&self.hub, self.port, false);
            }
            Err(mpsc::TrySendError::Full(job)) => {
                self.waiting.push_front(Pending { owner, notice, job });
                return None;
            }
        }
        self.active = Some((owner, notice));
        self.busy = true;
        matches!(notice, Notice::Process).then_some(owner)
    }

    fn cancel(&mut self, owner: JsValue) -> Vec<Capability> {
        let mut flushes = Vec::new();
        let mut remove = |target, notice| {
            if target != owner {
                return false;
            }
            if let Notice::Flush(cap) = notice {
                flushes.push(cap);
            }
            true
        };
        if self.active.is_some_and(|(o, n)| remove(o, n)) {
            self.active = None;
        }
        self.waiting.retain(|p| !remove(p.owner, p.notice));
        flushes
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.hub.close(self.port);
    }
}

#[derive(Default)]
pub(crate) struct CodecsHost {
    class: Option<HostClassId>,
    port_setter: Option<ObjId>,
    pub(super) canvas_context: Option<ObjId>,
    immutable_getter: Option<ObjId>,
    pub(super) reader_methods: Option<[ObjId; 4]>,
    pub(super) entries: HashMap<u64, Entry>,
    worker: Option<Worker>,
    dequeues: Vec<JsValue>,
}
impl CodecsHost {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        self.class == Some(class)
    }
    pub(crate) fn trace(&self, id: u64, tr: &mut GcTracer) {
        if let Some(Entry::Image(i)) = self.entries.get(&id) {
            i.trace(tr);
        }
    }
    pub(crate) fn finalize(&mut self, id: u64) {
        self.entries.remove(&id);
    }
    pub(crate) fn shutdown(&mut self) {
        self.worker.take();
        self.entries.clear();
        self.dequeues.clear();
    }
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer) {
        if let Some(f) = self.canvas_context {
            tr.mark_obj(f);
        }
        if let Some(f) = self.port_setter {
            tr.mark_obj(f);
        }
        if let Some(methods) = self.reader_methods {
            for f in methods {
                tr.mark_obj(f);
            }
        }
        if let Some(f) = self.immutable_getter {
            tr.mark_obj(f);
        }
        for &v in &self.dequeues {
            tr.mark_value(v);
        }
        if let Some(w) = &self.worker {
            for (owner, notice) in w.active.iter().copied().chain(w.waiting.iter().map(|p| (p.owner, p.notice))) {
                tr.mark_value(owner);
                if let Notice::Flush(cap) = notice {
                    cap.trace(tr);
                }
            }
        }
    }
}

pub(crate) fn install(cx: &mut JsContext) -> JsResult<()> {
    with_host(cx, |vm, h| {
        if !crate::locks_js::secure_context(h) {
            return Ok(());
        }
        h.sub.codecs.class = Some(WebHost::register_dynamic_class(vm, "WebCodecsResource"));
        let key = vm.atoms.intern("onmessage");
        if let Some((SlotValue::Accessor { set, .. }, _)) = vm.get_own(h.protos["MessagePort"], key) {
            h.sub.codecs.port_setter = set;
        }
        let key = vm.atoms.intern("immutable");
        if let Some((SlotValue::Accessor { get, .. }, _)) = vm.get_own(vm.realm.buffer_proto, key) {
            h.sub.codecs.immutable_getter = get;
        }
        h.sub.codecs.canvas_context = crate::js_host::own(vm, h.protos["HTMLCanvasElement"], "getContext").as_obj();
        h.sub.codecs.reader_methods = Some(
            [
                ("ReadableStream", "getReader"),
                ("ReadableStreamDefaultReader", "read"),
                ("ReadableStreamDefaultReader", "cancel"),
                ("ReadableStreamDefaultReader", "releaseLock"),
            ]
            .map(|(class, key)| own(vm, h.protos[class], key).as_obj().unwrap()),
        );
        media::install(vm, h);
        codecs::install(vm, h);
        image::install(vm, h);
        Ok(())
    })
}

pub(super) fn wrap(vm: &mut Vm, h: &mut WebHost, proto: ObjId, value: Entry, slots: Vec<JsValue>) -> JsValue {
    let id = h.fresh_id();
    match &value {
        Entry::Media(m) => vm.heap.note_alloc(m.new_bytes()),
        Entry::Bitmap(Some(f)) => vm.heap.note_alloc(f.new_bytes()),
        _ => {}
    }
    let class_id = h.sub.codecs.class.unwrap();
    let obj = vm.alloc_object(Some(proto), ObjectKind::Host { class_id, data_id: id, internal: slots });
    h.sub.codecs.entries.insert(id, value);
    JsValue::from_obj(obj)
}
pub(super) fn resource_id(vm: &Vm, h: &WebHost, v: JsValue) -> Option<u64> {
    dyn_id(vm, v, h.sub.codecs.class?)
}
pub(super) fn error<T>(cx: &mut JsContext, name: &str, message: &str) -> JsResult<T> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, name, message)))
}
pub(super) fn option(cx: &mut JsContext, obj: JsValue, name: &str) -> JsResult<JsValue> {
    if obj.is_nullish() {
        return Ok(JsValue::UNDEFINED);
    }
    crate::js_host::prop(cx, obj, name)
}
pub(super) fn string(cx: &mut JsContext, obj: JsValue, name: &str) -> JsResult<String> {
    let v = option(cx, obj, name)?;
    Ok(cx.to_string(v)?.to_string())
}
pub(super) fn integer(cx: &mut JsContext, obj: JsValue, name: &str, default: Option<f64>, min: f64, max: f64) -> JsResult<f64> {
    let v = option(cx, obj, name)?;
    if v.is_undefined() {
        if let Some(n) = default {
            return Ok(n);
        }
    }
    let n = cx.to_number(v)?;
    if !n.is_finite() || n < min || n > max {
        return Err(cx.vm.type_error(&format!("Invalid {name}")));
    }
    Ok(n.trunc())
}
pub(super) fn uint(cx: &mut JsContext, obj: JsValue, name: &str, default: Option<usize>) -> JsResult<usize> {
    Ok(integer(cx, obj, name, default.map(|i| i as f64), 0., u32::MAX as f64)? as usize)
}
pub(super) fn dimensions(cx: &mut JsContext, init: JsValue, width: &str, height: &str) -> JsResult<Option<(usize, usize)>> {
    let mut read = |key| -> JsResult<Option<usize>> {
        let v = option(cx, init, key)?;
        if v.is_undefined() {
            return Ok(None);
        }
        let n = cx.to_number(v)?;
        if !(1. ..=u32::MAX as f64).contains(&n) {
            return Err(cx.vm.type_error("Invalid dimensions"));
        }
        Ok(Some(n as usize))
    };
    match (read(width)?, read(height)?) {
        (None, None) => Ok(None),
        (Some(w), Some(h)) => Ok(Some((w, h))),
        _ => Err(cx.vm.type_error("Expected both dimensions")),
    }
}
pub(super) fn time(cx: &mut JsContext, obj: JsValue, name: &str, default: Option<f64>) -> JsResult<f64> {
    integer(cx, obj, name, default, i64::MIN as f64, i64::MAX as f64)
}
pub(super) fn duration(cx: &mut JsContext, obj: JsValue, default: Option<f64>) -> JsResult<Option<f64>> {
    let v = option(cx, obj, "duration")?;
    if v.is_undefined() {
        return Ok(default);
    }
    let n = cx.to_number(v)?;
    if !n.is_finite() || n < 0. || n >= (u64::MAX as f64) {
        return Err(cx.vm.type_error("Invalid duration"));
    }
    Ok(Some(n.trunc()))
}
pub(super) fn dest_range(cx: &mut JsContext, dest: JsValue, required: usize) -> JsResult<(ObjId, usize)> {
    let Some(bytes) = cx.vm.as_bytes_view(dest) else {
        return Err(cx.vm.type_error("Expected attached BufferSource"));
    };
    if bytes.len() < required {
        return Err(cx.vm.type_error("Destination is too small"));
    }
    let obj = dest.as_obj().unwrap();
    let (buffer, offset) = match cx.vm.heap.obj(obj).kind {
        ObjectKind::TypedArray { buffer, byte_offset, .. } | ObjectKind::DataView { buffer, byte_offset, .. } => {
            (buffer, byte_offset)
        }
        _ => (obj, 0),
    };
    if !cx.vm.is_transferable_array_buffer(buffer) {
        let getter = with_host(cx, |_, h| Ok(h.sub.codecs.immutable_getter))?;
        if let Some(f) = getter {
            if cx.call(JsValue::from_obj(f), JsValue::from_obj(buffer), &[])?.as_bool() == Some(true) {
                return Err(cx.vm.type_error("Immutable destination"));
            }
        }
    }
    Ok((buffer, offset))
}
pub(super) fn dest_bytes(vm: &mut Vm, (id, offset): (ObjId, usize), len: usize) -> &mut [u8] {
    let ObjectKind::ArrayBuffer { data, .. } = &mut vm.heap.obj_mut(id).kind else { unreachable!() };
    &mut data[offset..offset + len]
}

fn start_worker(cx: &mut JsContext) -> JsResult<()> {
    if with_host(cx, |_, h| Ok(h.sub.codecs.worker.is_some()))? {
        return Ok(());
    }
    let (hub, wake, setter) =
        with_host(cx, |_, h| Ok((h.config.port_hub.clone().unwrap(), h.config.wake.clone(), h.sub.codecs.port_setter.unwrap())))?;
    let (receiver, sender) = hub.create_entangled_pair(wake, None);
    let worker_hub = hub.clone();
    let (tx, jobs) = mpsc::sync_channel::<Job>(1);
    let (done, rx) = mpsc::channel();
    let started = std::thread::Builder::new().name("web-codecs".into()).spawn(move || {
        while let Ok(job) = jobs.recv() {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).unwrap_or_else(|_| Err("Codec worker failed".into()));
            if done.send(result).is_err() {
                break;
            }
            if !signal(&worker_hub, sender, false) {
                break;
            }
        }
    });
    if started.is_err() {
        hub.close(receiver);
        hub.close(sender);
        return error(cx, "OperationError", "Unable to start the codec worker");
    }
    let port = with_host(cx, |vm, h| {
        let port = adopt_port(vm, h, receiver);
        take_ports(h, &[receiver]);
        h.sub.codecs.worker =
            Some(Worker { tx, rx, hub, port: sender, busy: false, failed: false, active: None, waiting: VecDeque::new() });
        Ok(port)
    })?;
    cx.root(port);
    let cb = cx.vm.new_native_fn("codecCompletion", 1, complete, false);
    cx.call(JsValue::from_obj(setter), port, &[JsValue::from_obj(cb)])?;
    Ok(())
}

pub(super) fn submit(
    cx: &mut JsContext,
    owner: JsValue,
    notice: Notice,
    job: impl FnOnce() -> ResultData + Send + 'static,
) -> JsResult<()> {
    start_worker(cx)?;
    with_host(cx, |_, h| {
        let w = h.sub.codecs.worker.as_mut().unwrap();
        w.waiting.push_back(Pending { owner, notice, job: Box::new(job) });
        Ok(())
    })?;
    dispatch_work(cx)
}

fn signal(hub: &PortHub, port: PortId, dequeue: bool) -> bool {
    let payload = WirePayload { root: WireValue::Bool(dequeue), nodes: vec![], ports: vec![] };
    hub.post(port, PortEnvelope::new(payload, String::new()))
}
pub(super) fn schedule_dequeue(cx: &mut JsContext, owner: JsValue) -> JsResult<()> {
    with_host(cx, |_, h| {
        let c = &mut h.sub.codecs;
        if c.dequeues.is_empty() {
            if let Some(w) = &c.worker {
                signal(&w.hub, w.port, true);
            }
        }
        c.dequeues.push(owner);
        Ok(())
    })
}
fn dispatch_work(cx: &mut JsContext) -> JsResult<()> {
    let start = with_host(cx, |_, h| Ok(h.sub.codecs.worker.as_mut().and_then(Worker::dispatch)))?;
    if let Some(owner) = start {
        codecs::dequeued(cx, owner)?;
    }
    Ok(())
}
fn complete(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let event = arg(a, 0).as_obj().unwrap();
    if own(cx.vm, event, "data").as_bool() == Some(true) {
        let targets = with_host(cx, |_, h| Ok(std::mem::take(&mut h.sub.codecs.dequeues)))?;
        for &owner in &targets {
            cx.root(owner);
        }
        for owner in targets {
            codecs::fire_dequeue(cx, owner)?;
        }
        return Ok(JsValue::UNDEFINED);
    }
    let task = with_host(cx, |_, h| {
        let Some(w) = &mut h.sub.codecs.worker else {
            return Ok(None);
        };
        let result = if w.failed {
            Err("Codec worker disconnected".into())
        } else if let Ok(result) = w.rx.try_recv() {
            result
        } else {
            return Ok(None);
        };
        let task = w.active.take().map(|(owner, notice)| (owner, notice, result));
        w.busy = false;
        Ok(task)
    })?;
    let delivered = if let Some((owner, notice, result)) = task {
        cx.root(owner);
        if let Notice::Flush(cap) = notice {
            cap.root(cx);
        }
        match notice {
            Notice::Image => image::completed(cx, owner, result),
            _ => codecs::completed(cx, owner, notice, result),
        }
        .or_else(|e| match e {
            JsException::Thrown(v) => crate::js_host::report_throw(cx, v),
            _ => Err(e),
        })
    } else {
        Ok(())
    };
    dispatch_work(cx)?;
    delivered?;
    Ok(JsValue::UNDEFINED)
}
pub(super) fn cancel(cx: &mut JsContext, owner: JsValue) -> JsResult<Vec<Capability>> {
    with_host(cx, |_, h| Ok(h.sub.codecs.worker.as_mut().map(|w| w.cancel(owner)).unwrap_or_default()))
}
pub(super) fn reject_all(cx: &mut JsContext, caps: Vec<Capability>, e: JsException) -> JsResult<()> {
    for cap in &caps {
        cap.root(cx);
    }
    for cap in caps {
        cap.settle(cx, Err(e.clone()))?;
    }
    Ok(())
}
pub(super) fn init_dict(cx: &mut JsContext, a: &[JsValue]) -> JsResult<JsValue> {
    let init = arg(a, 0);
    if !init.is_object() {
        return Err(cx.vm.type_error("Expected an options object"));
    }
    Ok(init)
}

// The offscreen surface uses the same Canvas2D backing and drawing implementation as a
// document canvas. Its internal node stays detached and is traced by the wrapper.
pub(super) fn install_pixel_sources(vm: &mut Vm, h: &mut WebHost) {
    let p = define_interface(vm, h, "OffscreenCanvas", "", |cx, _, a| {
        let proto = new_proto(cx, "OffscreenCanvas")?;
        let w = canvas_dimension(cx, arg(a, 0))?;
        let height = canvas_dimension(cx, arg(a, 1))?;
        with_host(cx, |vm, h| {
            crate::dom_bindings::reserve(vm, h, 1)?;
            let n = h.page.dom.create_element(makepad_web_dom::Namespace::Html, "canvas");
            h.page.dom.set_attr(n, "width", &w.to_string());
            h.page.dom.set_attr(n, "height", &height.to_string());
            h.set_owner(n, h.page.doc);
            h.detached_roots.insert(n);
            let surface = h.wrap_node(vm, n);
            Ok(wrap(vm, h, proto, Entry::Offscreen, vec![surface]))
        })
    });
    accessor(
        vm,
        p,
        "width",
        Some(|cx, t, _| offscreen_side(cx, t, "width", None)),
        Some(|cx, t, a| offscreen_side(cx, t, "width", Some(arg(a, 0)))),
    );
    accessor(
        vm,
        p,
        "height",
        Some(|cx, t, _| offscreen_side(cx, t, "height", None)),
        Some(|cx, t, a| offscreen_side(cx, t, "height", Some(arg(a, 0)))),
    );
    method(vm, p, "getContext", 1, |cx, t, a| {
        let canvas = offscreen(cx, t)?;
        let get = with_host(cx, |_, h| Ok(h.sub.codecs.canvas_context.unwrap()))?;
        cx.call(JsValue::from_obj(get), canvas, a)
    });
    method(vm, p, "transferToImageBitmap", 0, |cx, t, _| {
        let canvas = offscreen(cx, t)?;
        let frame = canvas_frame(cx, canvas)?;
        with_host(cx, |vm, h| {
            let n = h.node(vm, canvas, HostClass::Node)?;
            let Some(surface) = h.canvases.get_mut(&n) else {
                return Err(h.dom_exception(vm, "InvalidStateError", "Transferring requires a 2D context"));
            };
            surface.rgba.fill(0);
            surface.dirty = true;
            Ok(wrap(vm, h, h.protos["ImageBitmap"], Entry::Bitmap(Some(frame)), vec![]))
        })
    });
    let b = define_interface(vm, h, "ImageBitmap", "", crate::messaging_js::illegal);
    accessor(vm, b, "width", Some(|cx, t, _| bitmap_side(cx, t, true)), None);
    accessor(vm, b, "height", Some(|cx, t, _| bitmap_side(cx, t, false)), None);
    method(vm, b, "close", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            let id = resource_id(vm, h, t);
            match id.and_then(|id| h.sub.codecs.entries.get_mut(&id)) {
                Some(Entry::Bitmap(f)) => {
                    *f = None;
                    Ok(JsValue::UNDEFINED)
                }
                _ => Err(vm.type_error("Expected ImageBitmap")),
            }
        })
    });
    method(vm, vm.global, "createImageBitmap", 1, |cx, _, a| {
        let src = arg(a, 0);
        let result = with_host(cx, |vm, h| {
            let Some(o) = src.as_obj().filter(|&o| vm.object_proto(o) == Some(h.protos["ImageData"])) else {
                return Ok(None);
            };
            let w = own(vm, o, "width").as_number().unwrap_or(0.) as usize;
            let height = own(vm, o, "height").as_number().unwrap_or(0.) as usize;
            let data = own(vm, o, "data");
            let Some(bytes) = vm
                .as_bytes_view(data)
                .filter(|b| w > 0 && height > 0 && w.checked_mul(height).and_then(|n| n.checked_mul(4)) == Some(b.len()))
            else {
                return Err(vm.type_error("Invalid ImageData storage"));
            };
            Ok(Some(Frame::rgba(w, height, Arc::new(bytes.to_vec()), 0., None)))
        })
        .and_then(|frame| match frame {
            Some(f) => Ok(f),
            None => bitmap_source(cx, src),
        })
        .and_then(|frame| with_host(cx, |vm, h| Ok(wrap(vm, h, h.protos["ImageBitmap"], Entry::Bitmap(Some(frame)), vec![]))));
        promise(cx, result)
    });
}
fn canvas_dimension(cx: &mut JsContext, v: JsValue) -> JsResult<u32> {
    let n = cx.to_number(v)?;
    if !n.is_finite() || !(0. ..=u32::MAX as f64).contains(&n) {
        return Err(cx.vm.type_error("Invalid canvas size"));
    }
    Ok(n as u32)
}
fn offscreen(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    with_host(cx, |vm, h| match resource_id(vm, h, t).and_then(|id| h.sub.codecs.entries.get(&id)) {
        Some(Entry::Offscreen) => Ok(internal(vm, t, 0)),
        _ => Err(vm.type_error("Expected OffscreenCanvas")),
    })
}
fn offscreen_side(cx: &mut JsContext, t: JsValue, key: &str, set: Option<JsValue>) -> JsResult<JsValue> {
    let canvas = offscreen(cx, t)?;
    let value = set.map(|v| canvas_dimension(cx, v)).transpose()?;
    with_host(cx, |vm, h| {
        let n = h.node(vm, canvas, HostClass::Node)?;
        if let Some(v) = value {
            h.page.dom.set_attr(n, key, &v.to_string());
            crate::elem_bindings::changed(h, n, key);
        }
        let (w, height) = crate::canvas2d::canvas_dimensions(h.page.dom.element_data(n).unwrap());
        Ok(JsValue::number(if key == "width" { w } else { height } as f64))
    })
}
fn bitmap_side(cx: &mut JsContext, t: JsValue, width: bool) -> JsResult<JsValue> {
    with_host(cx, |vm, h| match resource_id(vm, h, t).and_then(|id| h.sub.codecs.entries.get(&id)) {
        Some(Entry::Bitmap(f)) => {
            Ok(JsValue::number(f.as_ref().map_or(0, |f| if width { f.visible.w } else { f.visible.h }) as f64))
        }
        _ => Err(vm.type_error("Expected ImageBitmap")),
    })
}
pub(super) fn bitmap_source(cx: &mut JsContext, source: JsValue) -> JsResult<Frame> {
    let (frame, canvas) = with_host(cx, |vm, h| match resource_id(vm, h, source).and_then(|id| h.sub.codecs.entries.get(&id)) {
        Some(Entry::Media(Media::Video(f))) | Some(Entry::Bitmap(Some(f))) => Ok((Some(f.clone()), source)),
        Some(Entry::Media(Media::Closed(..))) | Some(Entry::Bitmap(None)) => {
            Err(h.dom_exception(vm, "InvalidStateError", "Image source is closed"))
        }
        Some(Entry::Offscreen) => Ok((None, internal(vm, source, 0))),
        _ => Ok((None, source)),
    })?;
    match frame {
        Some(f) => Ok(f),
        None => canvas_frame(cx, canvas),
    }
}

fn canvas_frame(cx: &mut JsContext, source: JsValue) -> JsResult<Frame> {
    let (node, w, height, gpu) = with_host(cx, |vm, h| {
        let n = h.node(vm, source, HostClass::Node)?;
        let data =
            h.page.dom.element_data(n).filter(|e| e.is_html("canvas")).ok_or_else(|| vm.type_error("Expected a pixel source"))?;
        let (w, height) = crate::canvas2d::canvas_dimensions(data);
        if w == 0 || height == 0 {
            return Err(h.dom_exception(vm, "InvalidStateError", "Empty canvas"));
        }
        Ok((n, w, height, h.gpu3d.has_context(n)))
    })?;
    if gpu {
        #[cfg(feature = "webgl")]
        for api in ["webgl", "webgl2"] {
            // An existing context prevents get_context from creating another. Check its
            // origin before reading pixels, including when a page overrides getContext.
            let gl = crate::gpu_bridge::get_context(cx, source, api, JsValue::UNDEFINED)?;
            if gl.is_null() {
                continue;
            }
            with_host(cx, |vm, h| {
                use makepad_web_webgl::WebGlHostState;
                let clean = h
                    .gpu3d
                    .extension(std::any::TypeId::of::<WebGlHostState>())
                    .and_then(|state| state.downcast_mut::<WebGlHostState>())
                    .is_some_and(|s| s.context_id_for_js_obj(vm, gl).is_some_and(|id| s.is_context_origin_clean(id)));
                if !clean {
                    return Err(h.dom_exception(vm, "SecurityError", "Canvas is not origin-clean"));
                }
                Ok(())
            })?;
            break;
        }
    }
    with_host(cx, |vm, h| {
        let (w, height, pixels) = if gpu {
            crate::gpu_bridge::readback(h, node)
                .ok_or_else(|| h.dom_exception(vm, "InvalidStateError", "Canvas readback failed"))?
        } else if let Some(c) = h.canvases.get(&node) {
            (c.width, c.height, c.rgba.clone())
        } else {
            (w, height, vec![0; w as usize * height as usize * 4])
        };
        Ok(Frame::rgba(w as usize, height as usize, Arc::new(pixels), 0., None))
    })
}

#[derive(Clone)]
pub(super) struct Config {
    pub kind: Kind,
    pub codec: String,
    pub rate: u32,
    pub channels: usize,
    pub bitrate: u32,
    pub width: usize,
    pub height: usize,
    pub description: Arc<Vec<u8>>,
    pub limit: usize,
}

pub(super) fn config(cx: &mut JsContext, init: JsValue, kind: Kind) -> JsResult<(Config, JsValue)> {
    if !init.is_object() {
        return Err(cx.vm.type_error("Expected codec config"));
    }
    let value = option(cx, init, "codec")?;
    if value.is_undefined() {
        return Err(cx.vm.type_error("Missing codec string"));
    }
    let codec = cx.to_string(value)?.to_string();
    if codec.trim().is_empty() {
        return Err(cx.vm.type_error("Missing codec string"));
    }
    let obj = cx.vm.new_object();
    cx.root(JsValue::from_obj(obj));
    let name = cx.vm.new_string(&codec);
    field(cx.vm, obj, "codec", name);
    let known_audio =
        matches!(codec.as_str(), "opus" | "pcm" | "pcm-f32" | "pcm-s16" | "alaw" | "ulaw" | "mp3" | "vorbis" | "flac");
    let mut read = |name: &str, required: bool| -> JsResult<usize> {
        let v = option(cx, init, name)?;
        if v.is_undefined() && !required {
            return Ok(0);
        }
        let n = cx.to_number(v)?;
        if !n.is_finite() || n < 1. || n > u32::MAX as f64 {
            return Err(cx.vm.type_error(&format!("Invalid {name}")));
        }
        field(cx.vm, obj, name, JsValue::number(n.trunc()));
        Ok(n as usize)
    };
    let (rate, channels) =
        if kind.video() { (0, 0) } else { (read("sampleRate", known_audio)?, read("numberOfChannels", known_audio)?) };
    let (width, height) = match kind {
        Kind::VideoEnc => {
            let known = matches!(codec.as_str(), "png" | "mjpeg");
            (read("width", known)?, read("height", known)?)
        }
        Kind::VideoDec => (read("codedWidth", false)?, read("codedHeight", false)?),
        _ => (0, 0),
    };
    if (width == 0) != (height == 0) {
        return Err(cx.vm.type_error("Specify both dimensions"));
    }
    let bitrate = if kind.encode() { read("bitrate", false)? } else { 0 };
    let v = option(cx, init, "description")?;
    let description = if v.is_undefined() {
        Vec::new()
    } else {
        let d = cx.vm.as_bytes_view(v).map(<[u8]>::to_vec).ok_or_else(|| cx.vm.type_error("Expected decoder description"))?;
        let b = cx.vm.new_array_buffer(d.clone());
        field(cx.vm, obj, "description", JsValue::from_obj(b));
        d
    };
    let limit = cx.vm.budget.max_heap_bytes;
    Ok((
        Config {
            kind,
            codec,
            rate: rate as u32,
            channels,
            width,
            height,
            description: Arc::new(description),
            limit,
            bitrate: if bitrate == 0 { 64000 } else { bitrate as u32 },
        },
        JsValue::from_obj(obj),
    ))
}

pub(super) fn encoder_metadata(vm: &mut Vm, config: Option<&Config>) -> JsValue {
    let metadata = vm.new_object();
    if let Some(cfg) = config {
        let o = vm.new_object();
        let name = vm.new_string(&cfg.codec);
        field(vm, o, "codec", name);
        let dims = if cfg.kind.video() {
            [("codedWidth", cfg.width), ("codedHeight", cfg.height)]
        } else {
            [("sampleRate", cfg.rate as usize), ("numberOfChannels", cfg.channels)]
        };
        for (k, v) in dims {
            field(vm, o, k, JsValue::number(v as f64));
        }
        field(vm, metadata, "decoderConfig", JsValue::from_obj(o));
    }
    JsValue::from_obj(metadata)
}

pub(super) fn supported_config(cx: &mut JsContext, init: JsValue, kind: Kind) -> JsResult<JsValue> {
    let r = config(cx, init, kind).map(|(c, config)| {
        let o = cx.vm.new_object();
        field(cx.vm, o, "supported", JsValue::from_bool(c.supported()));
        field(cx.vm, o, "config", config);
        JsValue::from_obj(o)
    });
    promise(cx, r)
}
