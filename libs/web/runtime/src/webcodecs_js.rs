//! Realm-owned WebCodecs handles and a serial codec worker. The private message port
//! wakes the ordinary event loop only when work completes. JS never waits on the worker.
#![forbid(unsafe_code)]

use crate::canvas2d::{half_to_f32, png_color, ColorSpace, WideImage};
use crate::tree_build::ImageState;
use crate::fetch_js::Capability;
use crate::frames::FrameTask;
use crate::js_host::{accessor, arg, field, method, own, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{adopt_host_port, define_interface, dyn_id, take_ports};
use crate::structured_wire::{PortId, WirePayload, WireValue};
use crate::webcodecs_codecs::{self as codecs, Codec, Kind};
use crate::webcodecs_image::{self as image, Image, Picture};
use crate::webcodecs_media::{self as media, BitmapOptions, Frame, Media};
use crate::{PortEnvelope, PortHub};
use makepad_js::error::JsResult;
use makepad_js::object::{SlotValue, TypedArrayKind};
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsException, JsValue, ObjId};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{mpsc, Arc};

pub(super) enum Entry {
    Media(Media),
    Codec(Codec),
    Image(Image),
    ImageLink,
    /// An `OffscreenCanvas`'s token; `true` once it was transferred away.
    Offscreen(bool),
    Bitmap(Option<media::Frame>),
}
pub(super) enum Output {
    Media(Vec<Media>, Option<Config>),
    Picture(Picture),
    Readback(media::FrameCopy),
    /// The transformed first frame of an encoded image and whether its RGB is premultiplied.
    Bitmap((Frame, bool)),
    /// A paged blob read whole.
    Bytes(Vec<u8>),
}
pub(super) type ResultData = Result<Output, String>;
// Only this thread ever owns a platform codec, including during close and GC.
type Job = Box<dyn FnOnce(&mut HashMap<u64, codecs::Engine>) -> ResultData + Send>;
#[derive(Clone, Copy)]
pub(super) enum Notice {
    Process,
    Configure,
    Release,
    #[cfg(feature = "rtc")]
    Probe(Capability),
    Readback(Capability),
    Drain,
    Flush(Capability),
    Unsupported,
    Image,
    /// A `createImageBitmap(blob)` decode; its promise settles when the worker is done.
    Bitmap(Capability),
    /// `blob.text()`, `arrayBuffer()` or `bytes()` of a paged blob.
    BlobRead(Capability, crate::blob_js::BlobRead),
    /// A `FileReader` read of a paged blob: the reader's id and read generation.
    ReaderRead(u64, u64),
}

impl Notice {
    fn capability(self) -> Option<Capability> {
        match self {
            Notice::Flush(cap) | Notice::Bitmap(cap) | Notice::Readback(cap) | Notice::BlobRead(cap, _) => Some(cap),
            #[cfg(feature = "rtc")]
            Notice::Probe(cap) => Some(cap),
            _ => None,
        }
    }
}

struct Pending {
    owner: JsValue,
    notice: Notice,
    /// The frame whose realm the completion runs in (`None`: the worker's own).
    frame: Option<FrameTask>,
    job: Job,
}

struct Worker {
    tx: mpsc::SyncSender<Job>,
    rx: mpsc::Receiver<ResultData>,
    hub: Arc<PortHub>,
    port: PortId,
    busy: bool,
    failed: bool,
    active: Option<(JsValue, Notice, Option<FrameTask>)>,
    waiting: VecDeque<Pending>,
}

impl Worker {
    fn dispatch(&mut self) -> Option<JsValue> {
        if self.busy {
            return None;
        }
        let task = self.waiting.pop_front()?;
        let Pending { owner, notice, frame, job } = task;
        match self.tx.try_send(job) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.failed = true;
                signal(&self.hub, self.port, false);
            }
            Err(mpsc::TrySendError::Full(job)) => {
                self.waiting.push_front(Pending { owner, notice, frame, job });
                return None;
            }
        }
        self.active = Some((owner, notice, frame));
        self.busy = true;
        matches!(notice, Notice::Process).then_some(owner)
    }

    fn release(&mut self, id: u64) {
        self.waiting.push_front(Pending {
            owner: JsValue::UNDEFINED, notice: Notice::Release, frame: None,
            job: Box::new(move |engines| {
                engines.remove(&id);
                Ok(Output::Media(Vec::new(), None))
            }),
        });
        self.dispatch();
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
        if self.active.is_some_and(|(o, n, _)| remove(o, n)) {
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

/// The `ImageBitmap`s the WebGL and WebGPU uploads resolve by object (a page may call an
/// upload method it saved, past any wrapper): `(frame, origin-clean, premultiplied)`, the
/// frame `None` once closed.
#[derive(Default)]
pub(crate) struct BitmapStore {
    pub class: Option<HostClassId>,
    pub bitmaps: HashMap<u64, (Option<Frame>, bool, bool)>,
}

#[derive(Default)]
pub(crate) struct CodecsHost {
    pub(crate) bitmap_store: std::rc::Rc<std::cell::RefCell<BitmapStore>>,
    class: Option<HostClassId>,
    port_setter: Option<ObjId>,
    pub(super) canvas_context: Option<ObjId>,
    immutable_getter: Option<ObjId>,
    pub(super) reader_methods: Option<[ObjId; 4]>,
    pub(super) entries: HashMap<u64, Entry>,
    /// The `ImageBitmap`s the page may not read (taken from a cross-origin picture).
    tainted: HashSet<u64>,
    premultiplied: HashSet<u64>,
    worker: Option<Worker>,
    dequeues: Vec<(JsValue, FrameTask)>,
    /// `createImageBitmap` promises and the bitmaps their task resolves them with.
    bitmaps_ready: Vec<(Capability, JsValue)>,
    /// The `OffscreenCanvas` whose `getContext` is running: the context's `canvas`.
    pub(crate) offscreen_call: Option<JsValue>,
}
impl CodecsHost {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        self.class == Some(class)
    }
    pub(crate) fn trace_object(&self, _: HostClassId, id: u64, tr: &mut GcTracer) {
        if let Some(Entry::Image(i)) = self.entries.get(&id) {
            i.trace(tr);
        }
    }
    pub(crate) fn finalize_object(&mut self, _: HostClassId, id: u64) {
        self.bitmap_store.borrow_mut().bitmaps.remove(&id);
        if let Some(Entry::Codec(codec)) = self.entries.remove(&id) {
            self.release(codec.id);
        }
        self.tainted.remove(&id);
        self.premultiplied.remove(&id);
    }
    /// Whether the realm has the pixel interfaces (a secure context).
    pub(crate) fn entries_ready(&self) -> bool { self.class.is_some() }
    /// Drops `ImageBitmap` `id`'s pixels (`close()`, a transfer); `false` when `id` is none.
    pub(crate) fn close_bitmap(&mut self, id: u64) -> bool {
        let Some(Entry::Bitmap(f)) = self.entries.get_mut(&id) else { return false };
        *f = None;
        if let Some(b) = self.bitmap_store.borrow_mut().bitmaps.get_mut(&id) { b.0 = None; }
        true
    }
    pub(super) fn release(&mut self, id: u64) {
        if let Some(w) = &mut self.worker { w.release(id); }
    }
    pub(crate) fn shutdown(&mut self) {
        self.bitmap_store.borrow_mut().bitmaps.clear();
        self.worker.take();
        self.entries.clear();
        self.tainted.clear();
        self.premultiplied.clear();
        self.dequeues.clear();
        self.bitmaps_ready.clear();
    }
    /// Forgets the tasks queued for the documents for which `live` fails: they never run.
    pub(crate) fn retain_tasks(&mut self, mut live: impl FnMut(FrameTask) -> bool) {
        self.dequeues.retain(|&(_, task)| live(task));
        self.bitmaps_ready.retain(|(cap, _)| live(cap.owner()));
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
        for &(v, _) in &self.dequeues {
            tr.mark_value(v);
        }
        for (cap, bitmap) in &self.bitmaps_ready {
            cap.trace(tr);
            tr.mark_value(*bitmap);
        }
        if let Some(w) = &self.worker {
            for (owner, notice) in w.active.iter().map(|a| (a.0, a.1)).chain(w.waiting.iter().map(|p| (p.owner, p.notice))) {
                tr.mark_value(owner);
                if let Some(cap) = notice.capability() {
                    cap.trace(tr);
                }
            }
        }
    }
}

pub(crate) fn install(cx: &mut JsContext) -> JsResult<()> {
    let (vm, h) = host_parts(cx)?;
    h.sub.codecs.class = Some(vm.register_host_class("WebCodecsResource"));
    h.sub.codecs.bitmap_store.borrow_mut().class = h.sub.codecs.class;
    let key = vm.atoms.intern("onmessage");
    if let Some((SlotValue::Accessor { set, .. }, _)) = vm.get_own(h.proto(vm, "MessagePort"), key) {
        h.sub.codecs.port_setter = set;
    }
    let key = vm.atoms.intern("immutable");
    if let Some((SlotValue::Accessor { get, .. }, _)) = vm.get_own(vm.realm.buffer_proto, key) {
        h.sub.codecs.immutable_getter = get;
    }
    h.sub.codecs.canvas_context = crate::js_host::own(vm, h.proto(vm, "HTMLCanvasElement"), "getContext").as_obj();
    h.sub.codecs.reader_methods = Some(
        [
            ("ReadableStream", "getReader"),
            ("ReadableStreamDefaultReader", "read"),
            ("ReadableStreamDefaultReader", "cancel"),
            ("ReadableStreamDefaultReader", "releaseLock"),
        ]
        .map(|(class, key)| own(vm, h.proto(vm, class), key).as_obj().unwrap()),
    );
    media::install(vm, h);
    // Frames, audio data and chunks are plain values; coding them needs a secure context.
    if h.config.worker_scope.as_ref().map_or_else(|| crate::locks_js::secure_context(h), |w| w.secure_context) {
        codecs::install(vm, h);
        image::install(vm, h);
    }
    Ok(())
}

pub(super) fn wrap(vm: &mut Vm, h: &mut WebHost, proto: ObjId, value: Entry, slots: Vec<JsValue>) -> JsValue {
    let id = h.fresh_id();
    match &value {
        Entry::Media(m) => vm.heap.note_alloc(m.new_bytes()),
        Entry::Bitmap(Some(f)) => vm.heap.note_alloc(f.new_bytes()),
        _ => {}
    }
    let class_id = h.sub.codecs.class.unwrap();
    let obj = vm.alloc_host_object(Some(proto), class_id, id, slots);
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
    let (buffer, offset) = if let Some(view) = cx.vm.typed_array_info(obj) {
        (view.buffer, view.byte_offset)
    } else if let Some(view) = cx.vm.data_view_info(obj) {
        (view.buffer, view.byte_offset)
    } else {
        (obj, 0)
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
    let data = if vm.is_array_buffer(id) {
        vm.array_buffer_bytes_mut(id).expect("checked destination")
    } else {
        vm.shared_buffer_placeholder_mut(id).expect("shared destination").as_mut_slice()
    };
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
    let started = std::thread::Builder::new().name("web-codecs".into()).stack_size(crate::worker_thread::WORKER_STACK_BYTES).spawn(move || {
        let mut engines = HashMap::new();
        while let Ok(job) = jobs.recv() {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut engines))).unwrap_or_else(|_| Err("Codec worker failed".into()));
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
    // The worker serves every frame of the page; its port lives in the top-level realm.
    crate::frames::with_frame(cx, Some(None), |cx| {
        let port = with_host(cx, |vm, h| {
            let port = adopt_host_port(vm, h, receiver);
            take_ports(h, &[receiver]);
            h.sub.codecs.worker =
                Some(Worker { tx, rx, hub, port: sender, busy: false, failed: false, active: None, waiting: VecDeque::new() });
            Ok(port)
        })?;
        cx.root(port);
        let cb = cx.vm.new_native_fn("codecCompletion", 1, complete, false);
        cx.call(JsValue::from_obj(setter), port, &[JsValue::from_obj(cb)])?;
        Ok(())
    })
}

pub(super) fn submit(
    cx: &mut JsContext,
    owner: JsValue,
    notice: Notice,
    job: impl FnOnce() -> ResultData + Send + 'static,
) -> JsResult<()> {
    submit_codec(cx, owner, notice, move |_| job())
}

/// Reads a paged blob whole on the worker, off the page's thread; `notice` says who settles.
pub(crate) fn submit_blob_read(cx: &mut JsContext, owner: JsValue, notice: Notice, blob: crate::blob_js::BlobData) -> JsResult<()> {
    submit(cx, owner, notice, move || blob.read_all_bytes().map(Output::Bytes).map_err(|e| format!("The blob could not be read: {e}")))
}

pub(super) fn submit_codec(
    cx: &mut JsContext, owner: JsValue, notice: Notice,
    job: impl FnOnce(&mut HashMap<u64, codecs::Engine>) -> ResultData + Send + 'static,
) -> JsResult<()> {
    start_worker(cx)?;
    with_host(cx, |vm, h| {
        let frame = Some(FrameTask::of_receiver(vm, h, JsValue::UNDEFINED));
        let w = h.sub.codecs.worker.as_mut().unwrap();
        w.waiting.push_back(Pending { owner, notice, frame, job: Box::new(job) });
        Ok(())
    })?;
    dispatch_work(cx)
}

fn signal(hub: &PortHub, port: PortId, dequeue: bool) -> bool {
    let payload = WirePayload { root: WireValue::Bool(dequeue), nodes: vec![], ports: vec![], stream_ports: 0 };
    hub.post(port, PortEnvelope::new(payload, String::new()))
}
pub(super) fn schedule_dequeue(cx: &mut JsContext, owner: JsValue) -> JsResult<()> {
    let (vm, h) = host_parts(cx)?;
    let task = FrameTask::of_receiver(vm, h, JsValue::UNDEFINED);
    let c = &mut h.sub.codecs;
    if c.dequeues.is_empty() && c.bitmaps_ready.is_empty() {
        if let Some(w) = &c.worker {
            signal(&w.hub, w.port, true);
        }
    }
    c.dequeues.push((owner, task));
    Ok(())
}
/// Resolves `cap` with `bitmap` in a task of its own, never within `createImageBitmap`.
fn schedule_bitmap(cx: &mut JsContext, cap: Capability, bitmap: JsValue) -> JsResult<()> {
    cx.root(bitmap);
    start_worker(cx)?;
    let (_, h) = host_parts(cx)?;
    let c = &mut h.sub.codecs;
    if c.dequeues.is_empty() && c.bitmaps_ready.is_empty() {
        if let Some(w) = &c.worker {
            signal(&w.hub, w.port, true);
        }
    }
    c.bitmaps_ready.push((cap, bitmap));
    Ok(())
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
        let (targets, bitmaps) = with_host(cx, |_, h| {
            Ok((std::mem::take(&mut h.sub.codecs.dequeues), std::mem::take(&mut h.sub.codecs.bitmaps_ready)))
        })?;
        for &(owner, _) in &targets {
            cx.root(owner);
        }
        for (cap, bitmap) in &bitmaps {
            cap.root(cx);
            cx.root(*bitmap);
        }
        for (cap, bitmap) in bitmaps {
            let owner_task = cap.owner();
            if with_host(cx, |_, h| Ok(h.frame_task_live(owner_task)))? {
                crate::frames::with_frame(cx, Some(owner_task.frame), |cx| cap.settle(cx, Ok(bitmap)).map(|_| ()))?;
            }
        }
        for (owner, task) in targets {
            if with_host(cx, |_, h| Ok(h.frame_task_live(task)))? {
                crate::frames::with_frame(cx, Some(task.frame), |cx| codecs::fire_dequeue(cx, owner))?;
            }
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
        let task = w.active.take().map(|(owner, notice, frame)| (owner, notice, frame, result));
        w.busy = false;
        Ok(task.map(|(owner, notice, frame, result)| {
            let live = frame.map_or(true, |f| h.frame_task_live(f));
            (owner, notice, frame.map(|f| f.frame), live, result)
        }))
    })?;
    let delivered = if let Some((owner, notice, frame, live, result)) = task {
        cx.root(owner);
        if let Some(cap) = notice.capability() {
            cap.root(cx);
        }
        if !live {
            // Never execute a navigated/detached frame's codec or bitmap completion in realm 0;
            // only let FileReader settle its internal Done state without firing JS events.
            match notice {
                Notice::ReaderRead(id, generation) => crate::blob_js::reader_read_done(cx, id, generation, blob_bytes(result)),
                _ => Ok(()),
            }
        } else {
            crate::frames::with_frame(cx, frame, |cx| match notice {
                Notice::Release => Ok(()),
                Notice::Readback(cap) => {
                    let result = match result {
                        Ok(Output::Readback(copy)) => copy.finish(cx, owner),
                        _ => error(cx, "OperationError", "VideoFrame readback failed"),
                    };
                    cap.settle(cx, result).map(|_| ())
                }
                #[cfg(feature = "rtc")]
                Notice::Probe(cap) => {
                    let o = cx.vm.new_object();
                    field(cx.vm, o, "supported", JsValue::from_bool(result.is_ok()));
                    field(cx.vm, o, "config", owner);
                    cap.settle(cx, Ok(JsValue::from_obj(o))).map(|_| ())
                }
                Notice::Image => image::completed(cx, owner, result),
                Notice::Bitmap(cap) => bitmap_decoded(cx, cap, result),
                Notice::BlobRead(cap, kind) => crate::blob_js::blob_read_done(cx, cap, kind, blob_bytes(result)),
                Notice::ReaderRead(id, generation) => crate::blob_js::reader_read_done(cx, id, generation, blob_bytes(result)),
                _ => codecs::completed(cx, owner, notice, result),
            })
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

pub(super) fn install_pixel_sources(vm: &mut Vm, h: &mut WebHost) {
    crate::offscreen_js::install(vm, h);
    let b = define_interface(vm, h, "ImageBitmap", "", crate::messaging_js::illegal);
    accessor(vm, b, "width", Some(|cx, t, _| bitmap_side(cx, t, true)), None);
    accessor(vm, b, "height", Some(|cx, t, _| bitmap_side(cx, t, false)), None);
    method(vm, b, "close", 0, |cx, t, _| {
        let (vm, h) = host_parts(cx)?;
        match resource_id(vm, h, t) {
            Some(id) if h.sub.codecs.close_bitmap(id) => Ok(JsValue::UNDEFINED),
            _ => Err(vm.type_error("Expected ImageBitmap")),
        }
    });
    method(vm, vm.global, "createImageBitmap", 1, |cx, _, a| {
        let cap = Capability::new(cx)?;
        match create_bitmap(cx, a, cap) {
            Ok(()) => Ok(cap.value()),
            Err(e) => cap.settle(cx, Err(e)),
        }
    });
}

/// The options, and whether `imageOrientation: "none"` asks for a picture's stored pixels.
fn bitmap_options(cx: &mut JsContext, a: &[JsValue]) -> JsResult<(BitmapOptions, bool)> {
    let (crop, dict) = match a.len() {
        1 | 2 => (None, arg(a, 1)),
        5.. => {
            let mut long = |i| cx.to_int32(a[i]).map(i64::from);
            let (x, y, w, h) = (long(1)?, long(2)?, long(3)?, long(4)?);
            (Some((x + w.min(0), y + h.min(0), w.unsigned_abs() as u32, h.unsigned_abs() as u32)), arg(a, 5))
        }
        _ => return Err(cx.vm.type_error("Expected a source and an optional complete crop rectangle")),
    };
    if !dict.is_nullish() && !dict.is_object() {
        return Err(cx.vm.type_error("Expected ImageBitmapOptions dictionary"));
    }
    fn member(cx: &mut JsContext, dict: JsValue, name: &str, values: &[&'static str]) -> JsResult<&'static str> {
        let v = option(cx, dict, name)?;
        if v.is_undefined() {
            return Ok(values[0]);
        }
        let value = cx.to_string(v)?;
        values.iter().copied().find(|&s| s == value.as_ref()).ok_or_else(|| cx.vm.type_error(&format!("Invalid {name}")))
    }
    fn size(cx: &mut JsContext, dict: JsValue, name: &str) -> JsResult<Option<u32>> {
        let v = option(cx, dict, name)?;
        if v.is_undefined() {
            return Ok(None);
        }
        let n = cx.to_number(v)?.trunc();
        if !(0. ..=u32::MAX as f64).contains(&n) {
            return Err(cx.vm.type_error(&format!("Invalid {name}")));
        }
        Ok(Some(n as u32))
    }
    // Web IDL reads dictionary members in lexicographic order, including inherited getters.
    member(cx, dict, "colorSpaceConversion", &["default", "none"])?;
    let orientation = member(cx, dict, "imageOrientation", &["from-image", "none", "flipY"])?;
    let flip_y = orientation == "flipY";
    let premultiply = match member(cx, dict, "premultiplyAlpha", &["default", "none", "premultiply"])? {
        "default" => None,
        s => Some(s == "premultiply"),
    };
    let resize_height = size(cx, dict, "resizeHeight")?;
    let pixelated = member(cx, dict, "resizeQuality", &["low", "medium", "high", "pixelated"])? == "pixelated";
    let resize_width = size(cx, dict, "resizeWidth")?;
    if crop.is_some_and(|(_, _, w, h)| w == 0 || h == 0) {
        return Err(cx.vm.range_error("Empty bitmap crop"));
    }
    if resize_width == Some(0) || resize_height == Some(0) {
        return error(cx, "InvalidStateError", "Empty bitmap resize");
    }
    Ok((BitmapOptions { crop, flip_y, premultiply, resize_width, resize_height, pixelated }, orientation == "none"))
}

/// Settles `cap` later: in a task of its own, or when a Blob's worker completes.
fn create_bitmap(cx: &mut JsContext, a: &[JsValue], cap: Capability) -> JsResult<()> {
    let (options, stored) = bitmap_options(cx, a)?;
    let src = a[0];
    let blob = with_host(cx, |vm, h| Ok(h.try_id(vm, src, HostClass::Blob).and_then(|id| h.host_blobs.get(&id).cloned())))?;
    if let Some(blob) = blob {
        return queue_blob_decode(cx, cap, blob, options);
    }
    let image_data = image_data_frame(cx, src)?;
    let ((frame, clean), source_premultiplied) = if let Some(f) = image_data {
        (f, false)
    } else if let Some(f) = element_frame(cx, src, stored, options.resize_width.zip(options.resize_height))? {
        (f, false)
    } else {
        let source = bitmap_source(cx, src)?;
        let premultiplied = with_host(cx, |vm, h| Ok(resource_id(vm, h, src).is_some_and(|id| h.sub.codecs.premultiplied.contains(&id))))?;
        (source, premultiplied)
    };
    let bitmap = with_host(cx, |vm, h| {
        let (frame, premultiplied) = transform_bitmap(frame, options, source_premultiplied, vm.budget.max_heap_bytes)
            .map_err(|e| h.dom_exception(vm, "InvalidStateError", &e))?;
        Ok(new_bitmap(vm, h, frame, clean, premultiplied))
    })?;
    schedule_bitmap(cx, cap, bitmap)
}

/// An `ImageData`'s pixels as the 8-bit sRGB of a bitmap; `None` when `source` is none.
fn image_data_frame(cx: &mut JsContext, source: JsValue) -> JsResult<Option<(Frame, bool)>> {
    let (vm, _) = host_parts(cx)?;
    let Some((data, w, height, space)) = crate::structured_wire::image_parts(vm, source) else {
        return Ok(None);
    };
    let (w, height) = (w as usize, height as usize);
    let float = data.as_obj().and_then(|d| vm.typed_array_info(d)).is_some_and(|i| i.kind == TypedArrayKind::Float16);
    let len = w.checked_mul(height).and_then(|n| n.checked_mul(if float { 8 } else { 4 }));
    let Some(bytes) = vm.as_bytes_view(data).filter(|b| w > 0 && height > 0 && len == Some(b.len())) else {
        return Err(vm.type_error("Invalid ImageData storage"));
    };
    if !float && space == ColorSpace::Srgb {
        return Ok(Some((Frame::rgba(w, height, Arc::new(bytes.to_vec()), 0., None), true)));
    }
    let floats = if float {
        bytes.chunks_exact(2).map(|b| half_to_f32(u16::from_le_bytes([b[0], b[1]]))).collect()
    } else {
        bytes.iter().map(|&v| f32::from(v) / 255.).collect()
    };
    Ok(Some((wide_frame(WideImage { width: w as u32, height: height as u32, space, float, rgba: floats }), true)))
}

/// A frame of `image`: its 8-bit sRGB picture, with the image beside it.
fn wide_frame(image: WideImage) -> Frame {
    let mut frame = Frame::rgba(image.width as usize, image.height as usize, Arc::new(image.srgb8()), 0., None);
    frame.wide = Some(Arc::new(image));
    frame
}

/// The wide pixels of `ImageBitmap` `v`, when it has some.
pub(crate) fn bitmap_wide(vm: &Vm, h: &WebHost, v: JsValue) -> Option<Arc<WideImage>> {
    match h.sub.codecs.entries.get(&resource_id(vm, h, v)?)? {
        Entry::Bitmap(Some(f)) => f.wide.clone(),
        _ => None,
    }
}

/// Gives the new `ImageBitmap` `v` its wide pixels.
pub(crate) fn set_bitmap_wide(vm: &Vm, h: &mut WebHost, v: JsValue, wide: Arc<WideImage>) {
    let Some(id) = resource_id(vm, h, v) else { return };
    if let Some(Entry::Bitmap(Some(f))) = h.sub.codecs.entries.get_mut(&id) {
        f.wide = Some(wide);
    }
}

/// A new `ImageBitmap` of `frame`; one taken from a cross-origin picture is not origin-clean.
pub(super) fn new_bitmap(vm: &mut Vm, h: &mut WebHost, frame: Frame, clean: bool, premultiplied: bool) -> JsValue {
    let bitmap = wrap(vm, h, h.proto(vm, "ImageBitmap"), Entry::Bitmap(Some(frame.clone())), vec![]);
    if let Some(id) = resource_id(vm, h, bitmap) {
        h.sub.codecs.bitmap_store.borrow_mut().bitmaps.insert(id, (Some(frame), clean, premultiplied));
        if !clean { h.sub.codecs.tainted.insert(id); }
        if premultiplied { h.sub.codecs.premultiplied.insert(id); }
    }
    bitmap
}

/// The picture of an `<img>` or the current frame of a `<video>`, and whether its page may
/// read it; `None` for a source that is neither. One without pixels is an `InvalidStateError`.
fn element_frame(cx: &mut JsContext, source: JsValue, stored: bool, size: Option<(u32, u32)>) -> JsResult<Option<(Frame, bool)>> {
    let (vm, h) = host_parts(cx)?;
    let node = h.try_id(vm, source, HostClass::Node).and_then(|id| std::num::NonZeroU32::new(id as u32)).map(makepad_web_dom::NodeId);
    let Some((n, data)) = node.and_then(|n| Some((n, h.page.dom.element_data(n)?))) else { return Ok(None) };
    let data_is_video = data.is_html("video");
    // An `<img>`, or SVG's `<image>`.
    let picture = if data.is_html("img") || (data.tag == "image" && !data.is_html("image")) {
        picture_pixels(vm, h, n, stored, size)?
    } else if data.is_html("video") {
        let clean = crate::gpu_bridge::video_clean(h, n);
        h.media_playback.video_frame_rgba(n).map(|(w, ht, rgba)| (w, ht, rgba, clean))
    } else {
        return Ok(None);
    };
    let Some((w, ht, px, clean)) = picture.filter(|p| p.0 > 0 && p.1 > 0) else {
        return Err(h.dom_exception(vm, "InvalidStateError", "The source has no decoded picture"));
    };
    let wide = if data_is_video { None } else { wide_picture(h, n, w, ht, &px, stored) };
    let mut frame = Frame::rgba(w as usize, ht as usize, Arc::new(px), 0., None);
    frame.wide = wide.map(Arc::new);
    Ok(Some((frame, clean)))
}

/// Source samples for a wide destination, in the same orientation as `picture_pixels`.
pub(crate) fn wide_picture(h: &WebHost, n: makepad_web_dom::NodeId, width: u32, height: u32, rgba: &[u8], stored: bool) -> Option<WideImage> {
    let idx = picture_index(h, n)?;
    let samples = h.page.pictures.raster_samples.get(&idx)?;
    let float = samples.deep;
    let floats = match &samples.rgba16 {
        Some(values) if values.len() == rgba.len() => values.iter().map(|&v| f32::from(v) / 65535.).collect(),
        Some(_) => return None,
        None => rgba.iter().map(|&v| f32::from(v) / 255.).collect(),
    };
    let mut image = match &samples.color {
        Some(color) => color.wide(width, height, float, floats),
        None => WideImage { width, height, space: ColorSpace::Srgb, float, rgba: floats },
    };
    if let Some(&orientation) = h.page.pictures.exif.get(&idx).filter(|_| stored) {
        let turn = makepad_image_decode::inverse_exif_orientation(u16::from(orientation));
        let (w, ht, _) = h.page.pictures.raster_rgba.get(&idx)?;
        image.rgba = makepad_image_decode::orient_rgba(&image.rgba, *w as usize, *ht as usize, turn)?.0;
    }
    Some(image)
}

/// `media::transform_rgba`, keeping the wide pixels through a crop, resize or flip.
fn transform_bitmap(frame: Frame, options: BitmapOptions, source_premultiplied: bool, limit: usize) -> Result<(Frame, bool), String> {
    let wide = frame.wide.clone();
    let (mut out, premultiplied) = media::transform_rgba(frame, options, source_premultiplied, limit)?;
    if out.wide.is_none() {
        out.wide = wide.map(|image| Arc::new(transform_wide(&image, options, out.visible.w, out.visible.h)));
    }
    Ok((out, premultiplied))
}

/// The `w` by `h` result of `options` over `image`, sampled as `transform_rgba` samples bytes.
fn transform_wide(image: &WideImage, options: BitmapOptions, w: usize, h: usize) -> WideImage {
    let (x, y, cw, ch) = options.crop.unwrap_or((0, 0, image.width, image.height));
    let pixel = |cx: i64, cy: i64| -> [f32; 4] {
        let (sx, sy) = (x + cx, y + cy);
        if !(0..i64::from(image.width)).contains(&sx) || !(0..i64::from(image.height)).contains(&sy) {
            return [0.; 4];
        }
        let at = (sy as usize * image.width as usize + sx as usize) * 4;
        [image.rgba[at], image.rgba[at + 1], image.rgba[at + 2], image.rgba[at + 3]]
    };
    let (scale_x, scale_y) = (f64::from(cw) / w as f64, f64::from(ch) / h as f64);
    let mut rgba = Vec::with_capacity(w * h * 4);
    for dy in 0..h {
        let row = if options.flip_y { h - 1 - dy } else { dy };
        let sy = ((row as f64 + 0.5) * scale_y - 0.5).clamp(0., f64::from(ch - 1));
        for dx in 0..w {
            let sx = ((dx as f64 + 0.5) * scale_x - 0.5).clamp(0., f64::from(cw - 1));
            if options.pixelated {
                rgba.extend_from_slice(&pixel(sx.round() as i64, sy.round() as i64));
                continue;
            }
            let (x0, y0) = (sx as i64, sy as i64);
            let (x1, y1) = ((x0 + 1).min(i64::from(cw - 1)), (y0 + 1).min(i64::from(ch - 1)));
            let (a, b, c, d) = (pixel(x0, y0), pixel(x1, y0), pixel(x0, y1), pixel(x1, y1));
            let (fx, fy) = (sx.fract() as f32, sy.fract() as f32);
            for i in 0..4 {
                let top = a[i] * (1. - fx) + b[i] * fx;
                let bottom = c[i] * (1. - fx) + d[i] * fx;
                rgba.push(top * (1. - fy) + bottom * fy);
            }
        }
    }
    WideImage { width: w as u32, height: h as u32, space: image.space, float: image.float, rgba }
}

pub(crate) fn picture_index(h:&WebHost,n:makepad_web_dom::NodeId)->Option<usize> {
    h.page.pictures.images.get(&n).copied().or_else(||h.media.node_image.get(&n).copied())
}
/// The pixels of `<img>` `n`, `stored` as they are in the file rather than as its EXIF
/// orientation turns them. A vector picture without a size of its own is drawn at `size`.
pub(crate) fn picture_pixels(vm:&mut Vm,h:&mut WebHost,n:makepad_web_dom::NodeId,stored:bool,size:Option<(u32,u32)>)->JsResult<Option<(u32,u32,Vec<u8>,bool)>> {
    let Some(idx)=picture_index(h,n) else {return Ok(None)};
    let clean=crate::gpu_bridge::picture_clean(h,h.owner_document(n),n,idx);
    match h.page.pictures.states.get(idx).copied() {
        Some(ImageState::Failed)=>Err(h.dom_exception(vm,"InvalidStateError","The image is broken")),
        Some(ImageState::Svg{intrinsic,..})=>{
            let Some(data)=h.page.dom.element_data(n) else {return Ok(None)};
            let side=|key:&str,own:Option<f32>|data.attr(key).and_then(|s|s.trim().parse::<u32>().ok())
                .unwrap_or_else(||own.map_or(0,|v|v.round().max(0.) as u32));
            let (mut w,mut ht)=(side("width",intrinsic.abs_w),side("height",intrinsic.abs_h));
            if w==0 || ht==0 {(w,ht)=size.unwrap_or((w,ht));}
            if w==0 || ht==0 || (w as usize).saturating_mul(ht as usize)>crate::canvas2d::MAX_CANVAS_PIXELS {return Ok(None)}
            let Some(pic)=h.page.pictures.svg_text.get(&idx).and_then(|text|makepad_web_paint::SvgPicture::parse(text)) else {return Ok(None)};
            let fb=makepad_web_paint::rasterize_svg_document(&pic.doc,w,ht,false);
            Ok(Some((fb.width,fb.height,fb.rgba,clean)))
        }
        _=>{
            // Only a file that carries an orientation differs from the turned pixels.
            if stored && h.page.pictures.exif.contains_key(&idx) {
                return Ok(crate::media_js::stored_rgba(&h.page.pictures,idx).map(|(w,ht,rgba)|(w,ht,rgba,clean)))
            }
            Ok(h.page.pictures.raster_rgba.get(&idx).filter(|(w,ht,_)|*w>0 && *ht>0)
                .map(|(w,ht,rgba)|(*w,*ht,(**rgba).clone(),clean)))
        }
    }
}
/// `createImageBitmap(blob)`: the image (PNG, JPEG, WebP, GIF, ...) decodes off the page's thread
/// within the page's image limits and the realm's heap budget; a corrupt, unknown or oversized
/// one rejects with `InvalidStateError`.
fn queue_blob_decode(cx: &mut JsContext, cap: Capability, blob: crate::blob_js::BlobData, options: BitmapOptions) -> JsResult<()> {
    if blob.len() > crate::fetch_worker::IMAGE_LIMITS.max_decoded_bytes {
        return error(cx, "InvalidStateError", "The source image is too large");
    }
    // The browser's own picture limits, and never more than the realm's heap budget.
    let page = crate::fetch_worker::IMAGE_LIMITS;
    let limits = makepad_image_decode::Limits { max_decoded_bytes: cx.vm.budget.max_heap_bytes.min(page.max_decoded_bytes), ..page };
    submit(cx, cap.value(), Notice::Bitmap(cap), move || {
        // A paged blob is read here, on the worker.
        let data = blob.bytes().map_err(|e| format!("The source image could not be read: {e}"))?;
        let data = &data[..];
        makepad_image_decode::detect_image_format(data).ok_or("The source image could not be decoded")?;
        let pic = makepad_image_decode::decode_with(std::path::Path::new(""), data, &limits).map_err(|e| e.to_string())?;
        let (w, h) = (pic.width, pic.height);
        let rgba_len = w.checked_mul(h).and_then(|n| n.checked_mul(4));
        let first = pic.frames.into_iter().next().filter(|f| w > 0 && h > 0 && rgba_len == Some(f.len())).ok_or("The image has no frame")?;
        let frame = match png_color(data) {
            Some(color) => {
                let floats = first.iter().map(|&v| f32::from(v) / 255.).collect();
                wide_frame(color.wide(w as u32, h as u32, false, floats))
            }
            None => Frame::rgba(w, h, Arc::new(first), 0., None),
        };
        transform_bitmap(frame, options, false, limits.max_decoded_bytes).map(Output::Bitmap)
    })
}

fn blob_bytes(result: ResultData) -> Result<Vec<u8>, String> {
    match result {
        Ok(Output::Bytes(bytes)) => Ok(bytes),
        Ok(_) => Err("The blob could not be read".into()),
        Err(msg) => Err(msg),
    }
}

fn bitmap_decoded(cx: &mut JsContext, cap: Capability, result: ResultData) -> JsResult<()> {
    let settled = match result {
        Ok(Output::Bitmap((frame, pm))) => with_host(cx, |vm, h| Ok(new_bitmap(vm, h, frame, true, pm))),
        Ok(_) => error(cx, "InvalidStateError", "The source image could not be decoded"),
        Err(msg) => error(cx, "InvalidStateError", &msg),
    };
    if let Ok(v) = &settled { cx.root(*v); }
    cap.settle(cx, settled).map(|_| ())
}

/// The RGBA pixels of an `ImageBitmap` or `VideoFrame` (top row first) and whether the page may
/// read them, for WebGL/WebGPU uploads; `None` for any other value or a closed one.
pub(crate) fn bitmap_rgba(vm: &Vm, h: &WebHost, v: JsValue) -> Option<(u32, u32, Vec<u8>, bool)> {
    let id = resource_id(vm, h, v)?;
    let (Entry::Bitmap(Some(f)) | Entry::Media(Media::Video(f))) = h.sub.codecs.entries.get(&id)? else { return None };
    let px = f.visible_rgba(vm.budget.max_heap_bytes).ok()?;
    Some((f.visible.w as u32, f.visible.h as u32, px, !h.sub.codecs.tainted.contains(&id)))
}
/// Whether `v` is a `VideoFrame` that was closed.
pub(crate) fn is_closed_frame(vm: &Vm, h: &WebHost, v: JsValue) -> bool {
    resource_id(vm, h, v).is_some_and(|id| matches!(h.sub.codecs.entries.get(&id), Some(Entry::Media(Media::Closed("VideoFrame", ..)))))
}
pub(crate) fn bitmap_clean(h: &WebHost, id: u64) -> bool { !h.sub.codecs.tainted.contains(&id) }
/// `Some(premultiplied)` when `v` is an open `ImageBitmap`; `None` for any other source.
pub(crate) fn bitmap_premultiplied(vm: &Vm, h: &WebHost, v: JsValue) -> Option<bool> {
    let id = resource_id(vm, h, v)?;
    matches!(h.sub.codecs.entries.get(&id)?, Entry::Bitmap(Some(_))).then(|| h.sub.codecs.premultiplied.contains(&id))
}
pub(super) fn canvas_dimension(cx: &mut JsContext, v: JsValue) -> JsResult<u32> {
    let n = cx.to_number(v)?;
    if !n.is_finite() || !(0. ..=u32::MAX as f64).contains(&n) {
        return Err(cx.vm.type_error("Invalid canvas size"));
    }
    Ok(n as u32)
}
fn bitmap_side(cx: &mut JsContext, t: JsValue, width: bool) -> JsResult<JsValue> {
    with_host(cx, |vm, h| match resource_id(vm, h, t).and_then(|id| h.sub.codecs.entries.get(&id)) {
        Some(Entry::Bitmap(f)) => {
            Ok(JsValue::number(f.as_ref().map_or(0, |f| if width { f.visible.w } else { f.visible.h }) as f64))
        }
        _ => Err(vm.type_error("Expected ImageBitmap")),
    })
}
/// The pixels of an `ImageBitmap`, `VideoFrame`, `OffscreenCanvas` or `<canvas>`, and whether
/// the page may read them.
pub(super) fn bitmap_source(cx: &mut JsContext, source: JsValue) -> JsResult<(Frame, bool)> {
    let (frame, canvas) = with_host(cx, |vm, h| match resource_id(vm, h, source).and_then(|id| h.sub.codecs.entries.get(&id).map(|e| (id, e))) {
        Some((id, Entry::Media(Media::Video(f)) | Entry::Bitmap(Some(f)))) => Ok((Some((f.clone(), !h.sub.codecs.tainted.contains(&id))), source)),
        Some((_, Entry::Media(Media::Closed(..)) | Entry::Bitmap(None))) => {
            Err(h.dom_exception(vm, "InvalidStateError", "Image source is closed"))
        }
        _ => Ok((None, crate::offscreen_js::surface(vm, h, source).unwrap_or(source))),
    })?;
    match frame {
        Some(f) => Ok(f),
        None => canvas_frame(cx, canvas),
    }
}

/// A canvas's pixels and whether they are origin-clean (a tainted WebGL canvas refuses).
pub(super) fn canvas_frame(cx: &mut JsContext, source: JsValue) -> JsResult<(Frame, bool)> {
    let (node, w, height, gpu) = with_host(cx, |vm, h| {
        let n = h.node(vm, source, HostClass::Node)?;
        let data =
            h.page.dom.element_data(n).filter(|e| e.is_html("canvas")).ok_or_else(|| vm.type_error("Expected a pixel source"))?;
        let (w, height) = crate::offscreen_js::backing_dimensions(&h.page.pictures, n, data);
        if w == 0 || height == 0 {
            return Err(h.dom_exception(vm, "InvalidStateError", "Empty canvas"));
        }
        if (w as usize).saturating_mul(height as usize) > crate::canvas2d::MAX_CANVAS_PIXELS {
            return Err(h.dom_exception(vm, "InvalidStateError", "The canvas is too large"));
        }
        if h.canvases.get(&n).is_some_and(|s| s.has_open_layers()) {
            return Err(h.dom_exception(vm, "InvalidStateError", "The canvas has open layers"));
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
    let (vm, h) = host_parts(cx)?;
    let mut wide = None;
    let (w, height, pixels) = if gpu {
        crate::gpu_bridge::readback(h, node)
            .ok_or_else(|| h.dom_exception(vm, "InvalidStateError", "Canvas readback failed"))?
    } else if let Some(c) = h.canvases.get(&node) {
        if let crate::canvas2d::Pixels::Wide(image) = c.source_pixels() { wide = Some(image); }
        (c.width, c.height, c.srgb8().into_owned())
    } else {
        (w, height, vec![0; w as usize * height as usize * 4])
    };
    if w == 0 || height == 0 { return Err(h.dom_exception(vm, "InvalidStateError", "Empty canvas")); }
    let mut frame = Frame::rgba(w as usize, height as usize, Arc::new(pixels), 0., None);
    frame.wide = wide;
    Ok((frame, crate::gpu_bridge::canvas_origin_clean(h, node)))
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
    #[cfg(feature = "rtc")]
    pub video: Option<codecs::VideoConfig>,
    #[cfg(feature = "rtc")]
    pub aac: bool,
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
        matches!(codec.as_str(), "opus" | "pcm" | "pcm-f32" | "pcm-s16" | "alaw" | "ulaw" | "mp3" | "vorbis" | "flac" | "mp4a.40.2");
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
            let known = matches!(codec.as_str(), "png" | "mjpeg") || matches!(codec.split_once('.').map(|s| s.0), Some("avc1" | "avc3" | "hvc1" | "hev1" | "av01" | "vp09"));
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
    #[cfg(feature = "rtc")]
    let video = if kind.video() && !matches!(codec.as_str(), "png" | "mjpeg") {
        codecs::VideoConfig::parse(cx, init, obj, kind, &codec, width as u32, height as u32, &description)?
    } else { None };
    let limit = cx.vm.budget.max_heap_bytes;
    Ok((
        Config {
            #[cfg(feature = "rtc")]
            video,
            #[cfg(feature = "rtc")]
            aac: with_host(cx, |_, h| Ok(h.config.media_backend.is_none() || h.media_playback.codec_support.aac))?,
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
        if !cfg.description.is_empty() && (cfg.kind.video() || cfg.codec == "mp4a.40.2") {
            let buffer = vm.new_array_buffer(cfg.description.as_ref().clone());
            field(vm, o, "description", JsValue::from_obj(buffer));
        }
        field(vm, metadata, "decoderConfig", JsValue::from_obj(o));
    }
    JsValue::from_obj(metadata)
}

pub(super) fn supported_config(cx: &mut JsContext, init: JsValue, kind: Kind) -> JsResult<JsValue> {
    let parsed = config(cx, init, kind);
    #[cfg(feature = "rtc")]
    if let Ok((cfg, object)) = &parsed {
        if (cfg.video.is_some() || cfg.codec == "mp4a.40.2") && kind.encode() {
            let cap = Capability::new(cx)?;
            let probe = cfg.clone();
            submit(cx, *object, Notice::Probe(cap), move || {
                probe.probe()?;
                Ok(Output::Media(Vec::new(), None))
            })?;
            return Ok(cap.value());
        }
    }
    let r = parsed.map(|(c, config)| {
        let o = cx.vm.new_object();
        field(cx.vm, o, "supported", JsValue::from_bool(c.supported()));
        field(cx.vm, o, "config", config);
        JsValue::from_obj(o)
    });
    Capability::from_result(cx, r)
}
