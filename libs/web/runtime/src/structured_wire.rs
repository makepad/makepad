//! The HTML structured clone as a thread-safe IR (`WirePayload`): what `MessagePort`,
//! `BroadcastChannel` and cross-frame `window.postMessage` carry between documents.
//!
//! Serialization walks the value once (depth, node and byte bounded), keeps cycles and shared
//! references as `NodeRef`s, and transfers `ArrayBuffer`s and `MessagePort`s atomically: every
//! check runs first, and only when the whole graph serialized are the buffers detached and the
//! ports neutered. Deserialization builds the graph in two passes: every object first, then
//! their contents, so references in any direction resolve.
//!
//! Cost: one visit per reachable object and property; byte copies for buffers that are not
//! transferred. Nothing here runs on the UI thread beyond the caller's own script turn.
use crate::blob_js::BlobData;
use crate::messaging_js::PortEndpoint;
use makepad_lock_free::Slot;
use crate::canvas2d::{ColorSpace, WideImage};
use crate::js_host::{own, prop, with_host, HostClass, WebHost};
use makepad_js::bigint::JsBigInt;
use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::vm::Vm;
use makepad_js::{Atom, HostClassId, JsContext, JsException, JsValue, ObjId, ObjectClass, PropFlags};
use std::borrow::Cow;
use std::collections::{hash_map::Entry, HashMap, HashSet};
use std::sync::Arc;

pub const MAX_WIRE_NODES: usize = 65_536;
pub const MAX_WIRE_DEPTH: usize = 128;
pub const MAX_WIRE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PortId(pub u64);

#[derive(Clone, Debug)]
pub struct WirePayload {
    pub root: WireValue,
    pub nodes: Vec<WireNode>,
    pub ports: Vec<PortId>,
    /// How many of the last `ports` carry transferred streams and are never `event.ports`.
    pub stream_ports: usize,
}

#[derive(Clone, Debug)]
pub enum WireValue {
    Undefined, Null, Bool(bool), Int(i32), Float(f64),
    BigInt { neg: bool, mag_le: Vec<u8> },
    Str(String),
    Utf16(Vec<u16>),
    NodeRef(u32),
}

/// A Blob's bytes. In process they stay the blob's shared backing, in memory or paged, and are
/// neither read nor copied; only a process crossing reads them out.
#[derive(Clone)]
pub struct WireBlob(pub(crate) BlobData);

impl std::fmt::Debug for WireBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "WireBlob({} bytes)", self.0.byte_len()) }
}

/// An `ArrayBuffer`'s node; a resizable one keeps its `maxByteLength`.
fn buffer_node(bytes: Vec<u8>, max_byte_length: Option<usize>) -> WireNode {
    match max_byte_length {
        Some(max_byte_length) => WireNode::ResizableArrayBuffer { bytes, max_byte_length },
        None => WireNode::ArrayBuffer(bytes),
    }
}

/// A bitmap's wide pixels: colour space name, whether they are `float16`, and little-endian floats.
pub type WirePixels = (String, bool, Arc<Vec<u8>>);

impl WireValue {
    pub(crate) fn boxed(self) -> Option<WireNode> {
        Some(match self {
            Self::Bool(b) => WireNode::BoxedBool(b),
            Self::Int(i) => WireNode::BoxedNumber(f64::from(i)),
            Self::Float(n) => WireNode::BoxedNumber(n),
            Self::Str(s) => WireNode::BoxedString(s),
            Self::Utf16(units) => WireNode::BoxedUtf16(units),
            Self::BigInt { neg, mag_le } => WireNode::BoxedBigInt { neg, mag_le },
            _ => return None,
        })
    }
}

#[derive(Clone, Debug)]
pub enum WireNode {
    PlainObject(Vec<(String, WireValue)>),
    Array { len: u32, entries: Vec<(u32, WireValue)>, props: Vec<(String, WireValue)> },
    Date(f64),
    RegExp { pattern: String, flags: String },
    BoxedBool(bool), BoxedNumber(f64), BoxedString(String), BoxedUtf16(Vec<u16>), BoxedBigInt { neg: bool, mag_le: Vec<u8> },
    ArrayBuffer(Vec<u8>),
    /// A resizable `ArrayBuffer`: its bytes and `maxByteLength`.
    ResizableArrayBuffer { bytes: Vec<u8>, max_byte_length: usize },
    TypedArray { kind: u8, buffer_node: u32, byte_offset: usize, len: usize },
    DataView { buffer_node: u32, byte_offset: usize, byte_len: usize },
    /// A view created without an explicit length on a resizable buffer.
    TrackingView { kind: Option<u8>, buffer_node: u32, byte_offset: usize },
    FileList(Vec<WireValue>),
    Map(Vec<(WireValue, WireValue)>),
    Set(Vec<WireValue>),
    Error { kind: String, name: String, message: String, cause: Option<Box<WireValue>> },
    DomException { name: String, message: String },
    Blob { mime: String, bytes: WireBlob, file_name: Option<String>, last_modified: Option<i64> },
    Port(usize), // index into WirePayload::ports
    ImageBitmap { width: usize, height: usize, rgba: Arc<Vec<u8>>, premultiplied: bool, wide: Option<WirePixels> },
    /// An `ImageData`; `data` is its pixel array's node.
    ImageData { width: u32, height: u32, space: String, float: bool, data: WireValue },
    /// A Geometry Interfaces object: its kind and values (`geometry::serialize`).
    Geometry { kind: u8, values: Vec<f64> },
    CryptoKey(crate::subtle_js::WireKey),
    /// A `VideoFrame` (`webcodecs_media::frame_to_wire`).
    VideoFrame { values: Vec<f64>, bytes: Arc<Vec<u8>> },
    /// A transferred `OffscreenCanvas`, which had no context.
    OffscreenCanvas { width: u32, height: u32, placeholder_bridge: Option<u64> },
    /// A transferred stream over the ports starting at `port`.
    Stream { kind: StreamKind, port: usize },
    /// A transferred `MediaSourceHandle`.
    MediaSourceHandle(BridgeWire),
    /// A `WebAssembly.Module`.
    WasmModule(ModuleWire),
}

/// Cluster-bound objects share the site protocol's process-local module tag. The
/// codec strips the entire object on process crossings. Only the in-process clone
/// graph can hold a block or compiled module.
#[derive(Clone, Default)]
pub struct ModuleWire(Option<(ClusterObject, crate::doc_policy::AgentCluster)>);

#[derive(Clone)]
enum ClusterObject {
    #[cfg(feature = "wasm")]
    WasmModule(Arc<dyn std::any::Any + Send + Sync>),
    SharedArrayBuffer(Arc<makepad_js::SharedBlock>),
}

pub(crate) fn isolated(h: &WebHost) -> bool {
    h.config.worker_scope.as_ref().map_or_else(|| h.page.cross_origin_isolated(), |s| s.cross_origin_isolated)
}

impl std::fmt::Debug for ModuleWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("ModuleWire") }
}

/// The agent cluster of the current realm.
fn current_agent(vm: &Vm, h: &WebHost) -> crate::doc_policy::AgentCluster {
    let context = crate::frame_proxy::caller_context(vm, h);
    h.agent_cluster(crate::frame_proxy::context_doc(h, context).unwrap_or(h.page.doc))
}

/// Process-local transfer records use the site's bridge tag. The last record
/// owns even the ports sent only in the transfer list (no graph references).
/// Copies of a frame message share one claim. Dropping the last unclaimed
/// record drops the endpoints and releases their queued messages.
#[derive(Clone, Default)]
pub struct BridgeWire(Option<Transfer>);

#[derive(Clone)]
enum Transfer {
    Media(Arc<crate::html_media::mse_worker::MseBridge>),
    Ports(Arc<Slot<Vec<Arc<PortEndpoint>>>>),
}

impl WirePayload {
    pub(crate) fn attach_transfers(&mut self, endpoints: Vec<Arc<PortEndpoint>>) {
        if endpoints.is_empty() { return; }
        let ports = Transfer::Ports(Arc::new(Slot::new(Some(endpoints))));
        self.nodes.push(WireNode::MediaSourceHandle(BridgeWire(Some(ports))));
    }

    pub(crate) fn has_transfers(&self) -> bool {
        matches!(self.nodes.last(), Some(WireNode::MediaSourceHandle(BridgeWire(Some(Transfer::Ports(_))))))
    }

    pub(crate) fn link_transfers(&self, receiver: &Arc<PortEndpoint>) -> bool {
        let Some(WireNode::MediaSourceHandle(BridgeWire(Some(Transfer::Ports(ports))))) = self.nodes.last() else { return false };
        ports.with(|ports| receiver.link_transfers(ports)).unwrap_or(false)
    }

    /// Peel off an abandoned queue's children without claiming any transfers
    /// still held by another copy of a frame message.
    pub(crate) fn discard_transfers(&mut self, pending: &mut Vec<Arc<PortEndpoint>>) {
        let Some(WireNode::MediaSourceHandle(BridgeWire(Some(Transfer::Ports(ports))))) = self.nodes.last_mut() else { return };
        if let Some(ports) = Arc::get_mut(ports).and_then(|slot| slot.replace(None)) {
            pending.extend(ports);
        }
    }

    pub(crate) fn take_transfers(&mut self) -> Option<Vec<Arc<PortEndpoint>>> {
        if self.ports.is_empty() { return Some(Vec::new()); }
        let WireNode::MediaSourceHandle(BridgeWire(Some(Transfer::Ports(ports)))) = self.nodes.pop()? else { return None };
        let endpoints = ports.replace(None)?;
        for port in &endpoints { port.leave_queue(); }
        endpoints.iter().map(|p| p.id).eq(self.ports.iter().copied()).then_some(endpoints)
    }
}

impl std::fmt::Debug for BridgeWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("BridgeWire") }
}

/// The engine's typed array kinds in their declaration order (`kind as u8` indexes it).
const TYPED_KINDS: [TypedArrayKind; 12] = {
    use TypedArrayKind::*;
    [Int8, Uint8, Uint8Clamped, Int16, Uint16, Int32, Uint32, Float32, Float64, BigInt64, BigUint64, Float16]
};

use crate::stream_transfer::{self, StreamKind};

/// The class of `v`, when it is an `ImageData` of any realm: its internal slots are `data`,
/// `width`, `height`, `colorSpace` and `pixelFormat`.
pub(crate) fn image_class(vm: &Vm, v: JsValue) -> Option<HostClassId> {
    let (class, _) = vm.host_data(v.as_obj()?)?;
    (vm.host_classes.get(class.0 as usize)?.name == "ImageData").then_some(class)
}

/// The pixel array, width, height and colour space of `v`, when it is an `ImageData`.
pub(crate) fn image_parts(vm: &Vm, v: JsValue) -> Option<(JsValue, u32, u32, ColorSpace)> {
    image_class(vm, v)?;
    let slot = |i| crate::js_host::internal(vm, v, i);
    let size = |i| slot(i).as_number().unwrap_or(0.) as u32;
    let space = slot(3).as_str_id().and_then(|name| ColorSpace::from_name(vm.str_of(name))).unwrap_or_default();
    Some((slot(0), size(1), size(2), space))
}

/// A new `ImageData` wrapper over `data` in the current realm.
pub(crate) fn image_wrapper(vm: &mut Vm, h: &mut WebHost, width: u32, height: u32, data: JsValue, space: ColorSpace, float: bool) -> JsValue {
    let roots = vm.temp_roots.len();
    vm.temp_roots.push(data);
    let class = vm.find_host_class("ImageData").unwrap_or_else(|| vm.register_host_class("ImageData"));
    let space = vm.new_string(space.name());
    vm.temp_roots.push(space);
    let format = vm.new_string(if float { "rgba-float16" } else { "rgba-unorm8" });
    vm.temp_roots.push(format);
    let proto = h.proto(vm, "ImageData");
    let slots = vec![data, JsValue::number(f64::from(width)), JsValue::number(f64::from(height)), space, format];
    let obj = vm.alloc_host_object(Some(proto), class, 0, slots);
    vm.temp_roots.truncate(roots);
    JsValue::from_obj(obj)
}

fn clone_error<T>(cx: &mut JsContext, message: &str) -> JsResult<T> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "DataCloneError", message)))
}

/// The transfer list supplies ordered commit queues. Indexing the queues
/// once also detects duplicates, even for objects absent from the graph.
#[derive(Clone, Copy)]
enum TransferSlot {
    Buffer(usize),
    Port(usize),
    Canvas(usize),
    Stream { kind: StreamKind, offset: usize },
    Image,
}

#[derive(Default)]
struct Writer {
    allow_shared: bool,
    nodes: Vec<WireNode>,
    memo: HashMap<ObjId, u32>,
    transfers: HashMap<ObjId, TransferSlot>,
    /// Transferred buffers, with the node that will take their bytes once committed.
    buffers: Vec<(ObjId, Option<u32>)>,
    ports: Vec<(ObjId, PortId)>,
    /// Transferred `ImageBitmap`s, closed once committed.
    bitmaps: Vec<ObjId>,
    /// Transferred `VideoFrame`s, closed once committed.
    frames: Vec<ObjId>,
    /// Transferred `OffscreenCanvas`es and their sizes, detached once committed.
    canvases: Vec<(ObjId, u32, u32)>,
    /// Transferred streams; their ports follow the transferred ports.
    streams: Vec<(ObjId, StreamKind)>,
    bytes: usize,
}

/// What `Writer::object` needs of an object, read before any script can run.
enum Shape {
    Plain, Array(u32), Date(f64), Boxed(JsValue), RegExp, Buffer(usize), Error, Host,
    Typed(TypedArrayKind, ObjId, usize, usize), View(ObjId, usize, usize), Map(bool),
    FileList(Vec<JsValue>),
    SharedArrayBuffer(Arc<makepad_js::SharedBlock>),
}

impl Writer {
    fn add_bytes(&mut self, cx: &mut JsContext, n: usize) -> JsResult<()> {
        self.bytes = self.bytes.saturating_add(n);
        if self.bytes > MAX_WIRE_BYTES { return clone_error(cx, "Structured clone exceeds the byte limit"); }
        Ok(())
    }

    fn value(&mut self, cx: &mut JsContext, v: JsValue, depth: usize) -> JsResult<WireValue> {
        cx.vm.tick()?;
        if v.is_undefined() { return Ok(WireValue::Undefined); }
        if v.is_null() { return Ok(WireValue::Null); }
        if let Some(b) = v.as_bool() { return Ok(WireValue::Bool(b)); }
        if let Some(i) = v.as_int() { return Ok(WireValue::Int(i)); }
        if let Some(n) = v.as_number() { return Ok(WireValue::Float(n)); }
        if let Some(s) = v.as_str_id() {
            if cx.vm.heap.is_ill_formed(s) {
                let units = cx.vm.str_to_utf16(s).into_owned();
                self.add_bytes(cx, units.len() * 2)?;
                return Ok(WireValue::Utf16(units));
            }
            let s = cx.vm.str_of(s).to_string();
            self.add_bytes(cx, s.len())?;
            return Ok(WireValue::Str(s));
        }
        if let Some(b) = v.as_bigint() {
            let big = cx.vm.heap.bigint(b);
            let neg = big.is_negative();
            let mag_le = big.magnitude_le();
            self.add_bytes(cx, mag_le.len())?;
            return Ok(WireValue::BigInt { neg, mag_le });
        }
        let Some(obj) = v.as_obj() else { return clone_error(cx, "Cannot clone a Symbol") };
        if let Some(&i) = self.memo.get(&obj) { return Ok(WireValue::NodeRef(i)); }
        self.object(cx, v, obj, depth).map(WireValue::NodeRef)
    }

    fn object(&mut self, cx: &mut JsContext, v: JsValue, src: ObjId, depth: usize) -> JsResult<u32> {
        if depth > MAX_WIRE_DEPTH || self.nodes.len() >= MAX_WIRE_NODES {
            return clone_error(cx, "Structured clone exceeds the object graph limit");
        }
        let window = with_host(cx, |vm, h| Ok(src == vm.global || crate::frame_proxy::resolve_window_ctx(vm, h, v).is_some()))?;
        if window { return clone_error(cx, "Cannot clone Window"); }
        cx.root(v);
        if cx.vm.object_class(src) == ObjectClass::Ordinary {
            if let Some((kind, values)) = crate::cssom_extra::geometry::serialize(cx, src)? {
                self.add_bytes(cx, values.len() * 8)?;
                let idx = self.nodes.len() as u32;
                self.nodes.push(WireNode::Geometry { kind, values });
                self.memo.insert(src, idx);
                return Ok(idx);
            }
        }
        let shape = match cx.vm.object_class(src) {
            ObjectClass::Ordinary => with_host(cx, |vm, h| Ok(crate::blob_js::file_list_contents(vm, h, v)))?
                .map_or(Shape::Plain, Shape::FileList),
            ObjectClass::Array => Shape::Array(cx.vm.array_len(src).unwrap()),
            ObjectClass::Date => Shape::Date(cx.vm.date_value(src).unwrap()),
            ObjectClass::BoxedPrimitive => Shape::Boxed(cx.vm.boxed_primitive(src).unwrap()),
            ObjectClass::RegExp => Shape::RegExp,
            ObjectClass::ArrayBuffer => {
                if let Some(block) = cx.vm.shared_block(src) {
                    if !self.allow_shared { return clone_error(cx, "A SharedArrayBuffer cannot cross agent clusters"); }
                    Shape::SharedArrayBuffer(block)
                } else {
                    let Some(bytes) = cx.vm.array_buffer_bytes(src) else { return clone_error(cx, "Cannot serialize this value") };
                    Shape::Buffer(bytes.len())
                }
            }
            ObjectClass::TypedArray | ObjectClass::DataView if !cx.vm.view_range_valid(src) => {
                return clone_error(cx, "Cannot clone an out-of-bounds view");
            }
            ObjectClass::TypedArray => {
                let view = cx.vm.typed_array_info(src).unwrap();
                Shape::Typed(view.kind, view.buffer, view.byte_offset, view.len)
            }
            ObjectClass::DataView => {
                let view = cx.vm.data_view_info(src).unwrap();
                Shape::View(view.buffer, view.byte_offset, view.byte_len)
            }
            ObjectClass::Map => Shape::Map(true),
            ObjectClass::Set => Shape::Map(false),
            ObjectClass::Error => Shape::Error,
            ObjectClass::Host => Shape::Host,
            _ => return clone_error(cx, "Cannot serialize this value"),
        };
        let idx = self.nodes.len() as u32;
        self.nodes.push(WireNode::Date(0.));
        self.memo.insert(src, idx);
        let node = match shape {
            Shape::Plain => WireNode::PlainObject(self.props(cx, v, src, depth, None)?),
            Shape::Array(len) => {
                let mut entries = Vec::new();
                let props = self.props(cx, v, src, depth, Some(&mut entries))?;
                WireNode::Array { len, entries, props }
            }
            Shape::Date(ms) => WireNode::Date(ms),
            Shape::Boxed(p) => match self.value(cx, p, depth)?.boxed() {
                Some(node) => node,
                None => return clone_error(cx, "Cannot clone this boxed primitive"),
            },
            Shape::RegExp => {
                let re = cx.vm.regexp_compiled(src).unwrap();
                WireNode::RegExp { pattern: re.pattern.to_string(), flags: re.flags_str.to_string() }
            }
            Shape::SharedArrayBuffer(block) => {
                let agent = with_host(cx, |vm, h| Ok(current_agent(vm, h)))?;
                WireNode::WasmModule(ModuleWire(Some((ClusterObject::SharedArrayBuffer(block), agent))))
            }
            Shape::Buffer(len) => {
                let handle = with_host(cx, |_, h| Ok(h.media_playback.handles.iter().find(|r| r.obj == src).map(|r| r.bridge.clone())))?;
                let slot = self.transfers.get(&src);
                if let Some(bridge) = handle {
                    // A `MediaSourceHandle` only moves.
                    if !matches!(slot, Some(TransferSlot::Buffer(_))) {
                        return clone_error(cx, "A MediaSourceHandle must be transferred");
                    }
                    WireNode::MediaSourceHandle(BridgeWire(Some(Transfer::Media(bridge))))
                } else if let Some(&TransferSlot::Buffer(i)) = slot {
                    self.buffers[i].1 = Some(idx);
                    WireNode::ArrayBuffer(Vec::new())
                } else {
                    self.add_bytes(cx, len)?;
                    cx.vm.check_alloc(len)?;
                    let bytes = cx.vm.array_buffer_bytes(src).unwrap().to_vec();
                    buffer_node(bytes, cx.vm.array_buffer_max_byte_length(src))
                }
            }
            Shape::Typed(kind, buffer, byte_offset, len) => {
                let buffer_node = self.buffer_ref(cx, buffer, depth)?;
                if cx.vm.view_tracks_length(buffer, src) {
                    WireNode::TrackingView { kind: Some(kind as u8), buffer_node, byte_offset }
                } else { WireNode::TypedArray { kind: kind as u8, buffer_node, byte_offset, len } }
            }
            Shape::View(buffer, byte_offset, byte_len) => {
                let buffer_node = self.buffer_ref(cx, buffer, depth)?;
                if cx.vm.view_tracks_length(buffer, src) {
                    WireNode::TrackingView { kind: None, buffer_node, byte_offset }
                } else { WireNode::DataView { buffer_node, byte_offset, byte_len } }
            }
            Shape::FileList(files) => {
                let mut entries = Vec::with_capacity(files.len());
                for file in files { entries.push(self.value(cx, file, depth + 1)?); }
                WireNode::FileList(entries)
            }
            Shape::Map(is_map) => {
                let entries: Vec<(JsValue, JsValue)> = cx.vm.collection_entries(src).unwrap().iter().flatten().copied().collect();
                for &(k, val) in &entries { cx.root(k); cx.root(val); }
                let mut pairs = Vec::with_capacity(entries.len());
                for (k, val) in entries {
                    let k = self.value(cx, k, depth + 1)?;
                    let val = if is_map { self.value(cx, val, depth + 1)? } else { WireValue::Undefined };
                    pairs.push((k, val));
                }
                if is_map { WireNode::Map(pairs) } else { WireNode::Set(pairs.into_iter().map(|p| p.0).collect()) }
            }
            Shape::Error => self.error(cx, v, src, depth)?,
            Shape::Host => self.host(cx, v, src, depth)?,
        };
        self.nodes[idx as usize] = node;
        Ok(idx)
    }

    fn buffer_ref(&mut self, cx: &mut JsContext, buffer: ObjId, depth: usize) -> JsResult<u32> {
        match self.value(cx, JsValue::from_obj(buffer), depth + 1)? {
            WireValue::NodeRef(i) => Ok(i),
            _ => clone_error(cx, "Invalid view buffer"),
        }
    }

    fn props(&mut self, cx: &mut JsContext, v: JsValue, src: ObjId, depth: usize,
        mut indexed: Option<&mut Vec<(u32, WireValue)>>) -> JsResult<Vec<(String, WireValue)>> {
        let keys = cx.vm.own_keys(src);
        cx.root_atoms(&keys);
        let mut out = Vec::new();
        for key in keys {
            cx.vm.tick()?;
            if cx.vm.atoms.is_symbol(key) || cx.vm.atoms.is_private(key)
                || !cx.vm.own_flags(src, key).is_some_and(|p| p.enumerable()) { continue; }
            let val = cx.get_v(v, key)?;
            let val = self.value(cx, val, depth + 1)?;
            match (key.as_index(), indexed.as_deref_mut()) {
                (Some(i), Some(list)) => list.push((i, val)),
                _ => out.push((cx.vm.atoms.to_rc(key).to_string(), val)),
            }
        }
        Ok(out)
    }

    fn error(&mut self, cx: &mut JsContext, v: JsValue, src: ObjId, depth: usize) -> JsResult<WireNode> {
        let proto = cx.vm.object_proto(src);
        let dom = with_host(cx, |_, h| Ok(proto.is_some_and(|p| h.is_dom_exception_proto(p))))?;
        let name = prop(cx, v, "name")?;
        let name = name.as_str_id().map_or_else(|| "Error".into(), |s| cx.vm.str_of(s).to_string());
        if dom {
            let message = prop(cx, v, "message")?;
            let message = cx.to_string(message)?.to_string();
            return Ok(WireNode::DomException { name, message });
        }
        // The serialized kind is the `name` script sees, when it is one of the standard ones;
        // the message only when it is the error's own.
        let name = match &*name {
            "EvalError" | "RangeError" | "ReferenceError" | "SyntaxError" | "TypeError" | "URIError" => name,
            _ => "Error".into(),
        };
        let message = if cx.vm.own_flags(src, Atom::MESSAGE).is_some_and(|f| f.0 & PropFlags::ACCESSOR == 0) {
            let message = cx.get_v(v, Atom::MESSAGE)?;
            cx.to_string(message)?.to_string()
        } else { String::new() };
        let cause = if cx.vm.own_flags(src, Atom::CAUSE).is_some() {
            let c = cx.get_v(v, Atom::CAUSE)?;
            Some(Box::new(self.value(cx, c, depth + 1)?))
        } else { None };
        Ok(WireNode::Error { kind: name.clone(), name, message, cause })
    }

    fn host(&mut self, cx: &mut JsContext, v: JsValue, src: ObjId, depth: usize) -> JsResult<WireNode> {
        match self.transfers.get(&src).copied() {
            Some(TransferSlot::Port(i)) => return Ok(WireNode::Port(i)),
            Some(TransferSlot::Stream { kind, offset }) => {
                return Ok(WireNode::Stream { kind, port: self.ports.len() + offset });
            }
            Some(TransferSlot::Canvas(i)) => {
                let (_, width, height) = self.canvases[i];
                let placeholder_bridge = with_host(cx, |vm, h| Ok(
                    crate::offscreen_js::canvas_node(vm, h, v).and_then(|n| h.placeholder_bridge(n))
                ))?;
                return Ok(WireNode::OffscreenCanvas { width, height, placeholder_bridge });
            }
            _ => {}
        }
        let image = image_parts(&cx.vm, v);
        if let Some((data, width, height, space)) = image {
            let float = data.as_obj().and_then(|d| cx.vm.typed_array_info(d))
                .is_some_and(|i| i.kind == TypedArrayKind::Float16);
            let data = self.value(cx, data, depth + 1)?;
            return Ok(WireNode::ImageData { width, height, space: space.name().to_string(), float, data });
        }
        if crate::messaging_js::port_of(cx, v)?.is_some() {
            return clone_error(cx, "A MessagePort must be in the transfer list");
        }
        match with_host(cx, |vm, h| Ok(crate::offscreen_js::bitmap_pixels(vm, h, v)))? {
            Some(Ok((width, height, rgba, premultiplied))) => {
                let wide = with_host(cx, |vm, h| Ok(crate::webcodecs_js::bitmap_wide(vm, h, v)))?.map(|image| {
                    let bytes = image.rgba.iter().flat_map(|v| v.to_le_bytes()).collect();
                    (image.space.name().to_string(), image.float, Arc::new(bytes))
                });
                self.add_bytes(cx, rgba.len() + wide.as_ref().map_or(0, |w: &WirePixels| w.2.len()))?;
                return Ok(WireNode::ImageBitmap { width, height, rgba, premultiplied, wide });
            }
            Some(Err(why)) => return clone_error(cx, why),
            None => {}
        }
        if let Some(key) = with_host(cx, |vm, h| Ok(crate::subtle_js::serialize_key(vm, h, v)))? {
            return Ok(WireNode::CryptoKey(key));
        }
        #[cfg(feature = "wasm")]
        if let Some(module) = with_host(cx, |vm, h| Ok(h.sub.wasm.module(vm, v).map(|m| (ClusterObject::WasmModule(m), current_agent(vm, h)))))? {
            return Ok(WireNode::WasmModule(ModuleWire(Some(module))));
        }
        if let Some((values, bytes)) = with_host(cx, |vm, h| Ok(crate::webcodecs_media::frame_to_wire(vm, h, v)))? {
            self.add_bytes(cx, bytes.len())?;
            return Ok(WireNode::VideoFrame { values, bytes });
        }
        let blob = with_host(cx, |vm, h| Ok(h.try_id(vm, v, HostClass::Blob).map(|id| h.host_blobs[&id].clone())))?;
        let Some(b) = blob else { return clone_error(cx, "Cannot clone this host object") };
        let last_modified = b.name.is_some().then_some(b.last_modified as i64);
        let (mime, file_name) = (b.mime.clone(), b.name.clone());
        Ok(WireNode::Blob { mime, bytes: WireBlob(b), file_name, last_modified })
    }
}

/// HTML StructuredSerializeWithTransfer: `value` into a payload, moving the buffers and ports of
/// `transfer`. `forbid_port` is the port being posted from, which may not travel with its message.
pub(crate) fn serialize_with_transfer(cx: &mut JsContext<'_>, value: JsValue, transfer: JsValue,
    forbid_port: Option<PortId>) -> JsResult<WirePayload> {
    let items = crate::messaging_js::transfer_sequence(cx, transfer)?;
    serialize_transfers(cx, value, &items, forbid_port)
}

pub(crate) fn serialize_transfers(cx: &mut JsContext<'_>, value: JsValue, transfer: &[JsValue],
    forbid_port: Option<PortId>) -> JsResult<WirePayload> {
    serialize(cx, value, transfer, forbid_port, true)
}

pub(crate) fn serialize_for_worker(cx: &mut JsContext<'_>, value: JsValue, transfer: &[JsValue],
    allow_shared: bool) -> JsResult<WirePayload> {
    serialize(cx, value, transfer, None, allow_shared)
}

fn serialize(cx: &mut JsContext<'_>, value: JsValue, transfer: &[JsValue],
    forbid_port: Option<PortId>, allow_shared: bool) -> JsResult<WirePayload> {
    cx.with_temp_roots(|cx| {
        cx.root(value);
        let mut w = Writer { allow_shared: allow_shared && with_host(cx, |_, h| Ok(isolated(h)))?, ..Writer::default() };
        if !transfer.is_empty() {
            let mut stream_sides = HashSet::new();
            let mut stream_offset = 0;
            transfer.iter().try_for_each(|&item| {
                let Some(src) = item.as_obj() else { return clone_error(cx, "Invalid transferable") };
                let Entry::Vacant(slot) = w.transfers.entry(src) else {
                    return clone_error(cx, "Duplicate transferable");
                };
                if w.buffers.len() + w.ports.len() + w.bitmaps.len() >= MAX_WIRE_NODES { return clone_error(cx, "Transfer list too large"); }
                if cx.vm.shared_block(src).is_some() { return clone_error(cx, "A SharedArrayBuffer cannot be transferred"); }
                // A mapped GPU range holds a detach key the sender cannot present; a Wasm memory is not detachable at all.
                let transferable = cx.vm.is_transferable_array_buffer(src);
                if !transferable && cx.vm.is_array_buffer(src) && cx.vm.array_buffer_bytes(src).is_some() {
                    #[cfg(feature = "wasm")]
                    let memory = with_host(cx, |vm, h| Ok(h.sub.wasm.is_memory_buffer(vm, src)))?;
                    #[cfg(not(feature = "wasm"))]
                    let memory = false;
                    if memory { return clone_error(cx, "A WebAssembly memory buffer cannot be transferred"); }
                    return Err(cx.vm.type_error("The ArrayBuffer cannot be detached"));
                }
                if transferable {
                    // Not once it was a `srcObject`, and not twice.
                    let spent = with_host(cx, |_, h| Ok(h.media_playback.handles.iter().any(|r| r.obj == src && (r.used || r.detached))))?;
                    if spent { return clone_error(cx, "The MediaSourceHandle cannot be transferred"); }
                    slot.insert(TransferSlot::Buffer(w.buffers.len()));
                    w.buffers.push((src, None));
                    return Ok(());
                }
                match with_host(cx, |vm, h| Ok(crate::offscreen_js::bitmap_open(vm, h, item)))? {
                    Some(true) => {
                        slot.insert(TransferSlot::Image);
                        w.bitmaps.push(src);
                        return Ok(());
                    }
                    Some(false) => return clone_error(cx, "The ImageBitmap is detached"),
                    None => {}
                }
                match with_host(cx, |vm, h| Ok(crate::offscreen_js::transferable(vm, h, item)))? {
                    Some(Ok((width, height))) => {
                        slot.insert(TransferSlot::Canvas(w.canvases.len()));
                        w.canvases.push((src, width, height));
                        return Ok(());
                    }
                    Some(Err(name)) => return with_host(cx, |vm, h| Err(h.dom_exception(vm, name, "The OffscreenCanvas cannot be transferred"))),
                    None => {}
                }
                if with_host(cx, |vm, h| Ok(crate::webcodecs_media::frame_to_wire(vm, h, item).is_some()))? {
                    slot.insert(TransferSlot::Image);
                    w.frames.push(src);
                    return Ok(());
                }
                if let Some(kind) = StreamKind::of(cx, item)? {
                    let Some(sides) = kind.sides(cx, item)? else { return clone_error(cx, "A locked stream cannot be transferred") };
                    let sides = sides.into_iter().filter(|v| !v.is_undefined());
                    if sides.clone().any(|side| stream_sides.contains(&side)) { return clone_error(cx, "Duplicate transferable"); }
                    stream_sides.extend(sides);
                    slot.insert(TransferSlot::Stream { kind, offset: stream_offset });
                    stream_offset += kind.ports();
                    w.streams.push((src, kind));
                    return Ok(());
                }
                match crate::messaging_js::port_of(cx, item)? {
                    Some(Some(id)) if forbid_port != Some(id) => {
                        slot.insert(TransferSlot::Port(w.ports.len()));
                        w.ports.push((src, id));
                        Ok(())
                    }
                    Some(Some(_)) => clone_error(cx, "A MessagePort cannot transfer itself"),
                    Some(None) => clone_error(cx, "The MessagePort is detached or closed"),
                    None => clone_error(cx, "Invalid or detached transferable"),
                }
            })?;
        }
        let root = w.value(cx, value, 0)?;
        // Each stream starts piping into its own channel, whose far end moves with the message.
        let user_ports = w.ports.len();
        for (src, kind) in w.streams {
            for port in stream_transfer::send(cx, kind, src)? {
                let Some(Some(id)) = crate::messaging_js::port_of(cx, port)? else { return clone_error(cx, "Stream transfer failed") };
                w.ports.push((port.as_obj().unwrap(), id));
            }
        }
        let stream_ports = w.ports.len() - user_ports;
        // Script run by getters may have detached a buffer or moved a port meanwhile.
        if w.buffers.iter().any(|(b, _)| !cx.vm.is_transferable_array_buffer(*b)) {
            return clone_error(cx, "A transferred buffer was detached during serialization");
        }
        for &(obj, id) in &w.ports {
            if crate::messaging_js::port_of(cx, JsValue::from_obj(obj))? != Some(Some(id)) {
                return clone_error(cx, "A transferred MessagePort was detached during serialization");
            }
        }
        // Commit: no fallible work and no script past this point.
        for (src, node) in w.buffers {
            with_host(cx, |_, h| {
                for record in h.media_playback.handles.iter_mut().filter(|r| r.obj == src) { record.detached = true; }
                Ok(())
            })?;
            let max_byte_length = cx.vm.array_buffer_max_byte_length(src);
            let Some(bytes) = cx.vm.take_transferable_array_buffer(src) else { unreachable!() };
            if let Some(i) = node { w.nodes[i as usize] = buffer_node(bytes, max_byte_length); }
        }
        let endpoints = with_host(cx, |vm, h| {
            for &frame in &w.frames { crate::webcodecs_media::detach_frame(vm, h, JsValue::from_obj(frame)); }
            for &bitmap in &w.bitmaps { crate::offscreen_js::detach_bitmap(vm, h, JsValue::from_obj(bitmap)); }
            for &(canvas, ..) in &w.canvases { crate::offscreen_js::detach(vm, h, JsValue::from_obj(canvas)); }
            Ok(w.ports.iter().map(|&(_, id)| crate::messaging_js::neuter(h, id)).collect::<Vec<_>>())
        })?;
        let ports = endpoints.iter().map(|e| e.id).collect();
        let mut payload = WirePayload { root, nodes: w.nodes, ports, stream_ports };
        payload.attach_transfers(endpoints);
        Ok(payload)
    })
}

/// HTML StructuredDeserializeWithTransfer into the current realm: the value and the ports of the
/// transfer list, in its order. The ports stay pinned until the caller hands them to script
/// (`messaging_js::take_ports` or `unpin`).
pub(crate) fn deserialize_wire(cx: &mut JsContext<'_>, payload: WirePayload) -> JsResult<(JsValue, Vec<JsValue>)> {
    let mark = cx.root_mark();
    let mut payload = payload;
    let Some(endpoints) = payload.take_transfers() else { return clone_error(cx, "Unavailable MessagePort transfer") };
    let ids = std::mem::take(&mut payload.ports);
    let result = deserialize_rooted(cx, Cow::Owned(payload), endpoints);
    if result.is_err() && !ids.is_empty() {
        with_host(cx, |_, h| { crate::messaging_js::abort_transfers(h, &ids); Ok(()) })?;
    }
    cx.root_reset(mark);
    result
}

fn deserialize_rooted(cx: &mut JsContext<'_>, payload: Cow<'_, WirePayload>, endpoints: Vec<Arc<PortEndpoint>>) -> JsResult<(JsValue, Vec<JsValue>)> {
    let (root, mut nodes, stream_ports): (_, Cow<'_, [WireNode]>, _) = match payload {
        Cow::Owned(payload) => (Cow::Owned(payload.root), Cow::Owned(payload.nodes), payload.stream_ports),
        Cow::Borrowed(payload) => (Cow::Borrowed(&payload.root), Cow::Borrowed(&payload.nodes), payload.stream_ports),
    };
    let user_ports = endpoints.len().saturating_sub(stream_ports);
    let ports = with_host(cx, |vm, h| Ok(endpoints.into_iter().enumerate().map(|(i, endpoint)| {
        let id = endpoint.id;
        let port = crate::messaging_js::adopt_transfer(vm, h, endpoint);
        if i >= user_ports { crate::messaging_js::hide_port(h, id); }
        port
    }).collect::<Vec<_>>()))?;
    for &p in &ports { cx.root(p); }
    cx.vm.check_alloc(nodes.len().saturating_mul(64))?;
    let mut objs: Vec<Option<ObjId>> = vec![None; nodes.len()];
    // Allocate buffers and files before the views and lists that refer to them.
    for pass in 0..2 {
        for i in 0..nodes.len() {
            let dependent = matches!(nodes[i], WireNode::TypedArray { .. } | WireNode::DataView { .. }
                | WireNode::TrackingView { .. } | WireNode::FileList(_));
            if dependent != (pass == 1) { continue; }
            // A unicast receiver can take the storage. Broadcast receivers borrow
            // the complete graph and copy only buffers that need local JS storage.
            let owned = match &mut nodes {
                Cow::Owned(nodes) => match &mut nodes[i] {
                    WireNode::ArrayBuffer(b) | WireNode::ResizableArrayBuffer { bytes: b, .. } => Some(std::mem::take(b)),
                    _ => None,
                },
                Cow::Borrowed(_) => None,
            };
            let obj = materialize(cx, &nodes[i], owned, &objs, &ports)?;
            cx.root(JsValue::from_obj(obj));
            objs[i] = Some(obj);
        }
    }
    let funcs = with_host(cx, |vm, h| { let i = h.realm_intrinsics(vm); Ok((i.map_set, i.set_add)) })?;
    for (i, node) in nodes.iter().enumerate() {
        cx.vm.tick()?;
        let obj = objs[i].unwrap();
        match node {
            WireNode::PlainObject(props) => fill(cx, obj, props, &objs)?,
            WireNode::Array { entries, props, .. } => {
                for (index, v) in entries {
                    let Some(key) = Atom::from_index(*index) else { continue };
                    let v = value_of(cx, v, &objs)?;
                    cx.vm.define_value(obj, key, v, PropFlags::DEFAULT);
                }
                fill(cx, obj, props, &objs)?;
            }
            WireNode::Map(pairs) => for (k, v) in pairs {
                let (k, v) = (value_of(cx, k, &objs)?, value_of(cx, v, &objs)?);
                cx.call(JsValue::from_obj(funcs.0), JsValue::from_obj(obj), &[k, v])?;
            },
            WireNode::Set(items) => for k in items {
                let k = value_of(cx, k, &objs)?;
                cx.call(JsValue::from_obj(funcs.1), JsValue::from_obj(obj), &[k])?;
            },
            WireNode::ImageData { data, .. } => {
                let data = value_of(cx, data, &objs)?;
                if let Some(slot) = cx.vm.host_internal_mut(obj).and_then(|slots| slots.first_mut()) { *slot = data; }
            }
            WireNode::Error { cause: Some(c), .. } => {
                let c = value_of(cx, c, &objs)?;
                cx.vm.define_value(obj, Atom::CAUSE, c, PropFlags::HIDDEN);
            }
            _ => {}
        }
    }
    let value = value_of(cx, &root, &objs)?;
    Ok((value, ports.into_iter().take(user_ports).collect()))
}

fn fill(cx: &mut JsContext, obj: ObjId, props: &[(String, WireValue)], objs: &[Option<ObjId>]) -> JsResult<()> {
    for (key, v) in props {
        let v = value_of(cx, v, objs)?;
        let key = cx.vm.atoms.intern(key);
        cx.vm.define_value(obj, key, v, PropFlags::DEFAULT);
    }
    Ok(())
}

fn value_of(cx: &mut JsContext, v: &WireValue, objs: &[Option<ObjId>]) -> JsResult<JsValue> {
    Ok(match v {
        WireValue::Undefined => JsValue::UNDEFINED,
        WireValue::Null => JsValue::NULL,
        WireValue::Bool(b) => JsValue::from_bool(*b),
        WireValue::Int(i) => JsValue::from_i32(*i),
        WireValue::Float(n) => JsValue::number(*n),
        WireValue::Str(s) => { let s = cx.vm.new_string(s); cx.root(s) }
        WireValue::Utf16(units) => { let s = cx.vm.new_string_utf16(units); cx.root(s) }
        WireValue::BigInt { neg, mag_le } => {
            let v = cx.vm.new_bigint(JsBigInt::from_magnitude_le(*neg, mag_le))?;
            cx.root(v)
        }
        WireValue::NodeRef(i) => JsValue::from_obj(objs.get(*i as usize).copied().flatten().ok_or_else(|| cx.vm.type_error("Corrupt structured clone"))?),
    })
}

fn materialize(cx: &mut JsContext, node: &WireNode, owned: Option<Vec<u8>>, objs: &[Option<ObjId>], ports: &[JsValue]) -> JsResult<ObjId> {
    let r = &cx.vm.realm;
    let obj = match node {
        WireNode::PlainObject(_) => cx.vm.alloc_ordinary(Some(r.object_proto)),
        WireNode::Array { len, .. } => cx.vm.new_array_with_len(*len),
        WireNode::Date(ms) => cx.vm.alloc_date(*ms),
        WireNode::BoxedBool(b) => cx.vm.alloc_boxed_primitive(Some(r.boolean_proto), JsValue::from_bool(*b)),
        WireNode::BoxedNumber(n) => cx.vm.alloc_boxed_primitive(Some(r.number_proto), JsValue::number(*n)),
        WireNode::BoxedString(s) => {
            let s = cx.vm.new_string(s);
            cx.vm.alloc_boxed_primitive(Some(cx.vm.realm.string_proto), s)
        }
        WireNode::BoxedUtf16(units) => {
            let s = cx.vm.new_string_utf16(units);
            cx.vm.alloc_boxed_primitive(Some(cx.vm.realm.string_proto), s)
        }
        WireNode::BoxedBigInt { neg, mag_le } => {
            let n = cx.vm.new_bigint(JsBigInt::from_magnitude_le(*neg, mag_le))?;
            cx.vm.alloc_boxed_primitive(Some(cx.vm.realm.bigint_proto), n)
        }
        WireNode::Map(_) => cx.vm.alloc_map(Some(r.collection_protos[0])),
        WireNode::Set(_) => cx.vm.alloc_set(Some(r.collection_protos[1])),
        WireNode::ArrayBuffer(bytes) | WireNode::ResizableArrayBuffer { bytes, .. } => {
            cx.vm.check_alloc(owned.as_ref().unwrap_or(bytes).len())?;
            let buffer = cx.vm.new_array_buffer(owned.unwrap_or_else(|| bytes.clone()));
            if let WireNode::ResizableArrayBuffer { max_byte_length, .. } = node {
                if !cx.vm.make_array_buffer_resizable(buffer, *max_byte_length) {
                    return Err(cx.vm.type_error("Corrupt resizable ArrayBuffer"));
                }
            }
            buffer
        }
        WireNode::FileList(items) => {
            let mut files = Vec::with_capacity(items.len());
            for item in items {
                let file = value_of(cx, item, objs)?;
                let id = with_host(cx, |vm, h| Ok(crate::blob_js::as_file(vm, h, file).map(|(id, _)| id)))?;
                let Some(id) = id else { return clone_error(cx, "Invalid FileList entry"); };
                files.push(id);
            }
            with_host(cx, |vm, h| {
                if h.file_list_slot.is_none() || h.try_proto(vm, "FileList").is_none() {
                    return Err(h.dom_exception(vm, "DataCloneError", "FileList is not available in this context"));
                }
                Ok(crate::blob_js::file_list(vm, h, &files))
            })?
        }
        &WireNode::TrackingView { kind, buffer_node, byte_offset } => {
            let buffer = view_buffer(cx, objs, buffer_node)?;
            let kind = kind.map(|k| TYPED_KINDS.get(k as usize).copied()
                .ok_or_else(|| cx.vm.type_error("Corrupt typed array"))).transpose()?;
            cx.vm.try_alloc_tracking_view(kind, buffer, byte_offset)
                .ok_or_else(|| cx.vm.type_error("Corrupt length-tracking view"))?
        }
        &WireNode::TypedArray { kind, buffer_node, byte_offset, len } => {
            let buffer = view_buffer(cx, objs, buffer_node)?;
            let kind = *TYPED_KINDS.get(kind as usize).ok_or_else(|| cx.vm.type_error("Corrupt typed array"))?;
            cx.vm.try_alloc_typed_array(kind, buffer, byte_offset, len)
                .ok_or_else(|| cx.vm.type_error("Corrupt typed array"))?
        }
        &WireNode::DataView { buffer_node, byte_offset, byte_len } => {
            let buffer = view_buffer(cx, objs, buffer_node)?;
            cx.vm.try_alloc_data_view(buffer, byte_offset, byte_len)
                .ok_or_else(|| cx.vm.type_error("Corrupt DataView"))?
        }
        WireNode::RegExp { pattern, flags } => {
            let ctor = JsValue::from_obj(r.regexp_ctor);
            let (p, f) = (cx.vm.new_string(pattern), cx.vm.new_string(flags));
            cx.root(p);
            cx.root(f);
            let re = cx.construct(ctor, &[p, f], ctor)?;
            return re.as_obj().ok_or_else(|| cx.vm.type_error("RegExp"));
        }
        WireNode::Error { kind, name, message, .. } => {
            let protos = cx.vm.realm.error_protos.clone();
            let proto = protos.iter().copied()
                .find(|&p| own(cx.vm, p, "name").as_str_id().is_some_and(|s| cx.vm.str_of(s) == &**kind))
                .unwrap_or(protos[0]);
            let o = cx.vm.new_error_with_proto(proto, name, message);
            if message.is_empty() { cx.vm.delete_own(o, Atom::MESSAGE); }
            return Ok(o);
        }
        WireNode::DomException { name, message } => {
            let (name, message) = (name.clone(), message.clone());
            return with_host(cx, |vm, h| match h.dom_exception(vm, &name, &message) {
                JsException::Thrown(v) => Ok(v.as_obj().unwrap()),
                e => Err(e),
            });
        }
        WireNode::Blob { mime, bytes, file_name, last_modified } => {
            let mut data = bytes.0.clone();
            (data.mime, data.name, data.last_modified) = (mime.clone(), file_name.clone(), last_modified.unwrap_or(0) as f64);
            return with_host(cx, |vm, h| Ok(crate::blob_js::alloc_blob(vm, h, data).as_obj().unwrap()));
        }
        WireNode::ImageBitmap { width, height, rgba, premultiplied, wide } => {
            let pixels = (*width, *height, rgba.clone(), *premultiplied);
            let size = (*width as u32, *height as u32);
            let wide = wide.clone().map(|(space, float, bytes)| Arc::new(WideImage {
                width: size.0, height: size.1, float,
                space: ColorSpace::from_name(&space).unwrap_or_default(),
                rgba: bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect(),
            }));
            return with_host(cx, |vm, h| match crate::offscreen_js::bitmap_from_pixels(vm, h, pixels).and_then(|v| v.as_obj()) {
                Some(bitmap) => {
                    if let Some(wide) = wide {
                        crate::webcodecs_js::set_bitmap_wide(vm, h, JsValue::from_obj(bitmap), wide);
                    }
                    Ok(bitmap)
                }
                None => Err(h.dom_exception(vm, "DataCloneError", "ImageBitmap is not available in this context")),
            });
        }
        WireNode::ImageData { width, height, space, float, .. } => {
            let (width, height, float) = (*width, *height, *float);
            let space = ColorSpace::from_name(space).unwrap_or_default();
            return with_host(cx, |vm, h| {
                if h.try_proto(vm, "ImageData").is_none() {
                    return Err(h.dom_exception(vm, "DataCloneError", "ImageData is not available in this context"));
                }
                let image = image_wrapper(vm, h, width, height, JsValue::UNDEFINED, space, float);
                image.as_obj().ok_or_else(|| vm.type_error("Corrupt ImageData"))
            });
        }
        &WireNode::OffscreenCanvas { width, height, placeholder_bridge } => {
            return with_host(cx, |vm, h| {
                let Some(proto) = h.try_proto(vm, "OffscreenCanvas") else {
                    return Err(h.dom_exception(vm, "DataCloneError", "OffscreenCanvas is not available in this context"));
                };
                let canvas = crate::offscreen_js::create(vm, h, proto, width, height)?;
                if let Some(key) = placeholder_bridge {
                    if !crate::offscreen_js::canvas_node(vm, h, canvas).is_some_and(|n| h.bind_placeholder(n, key)) {
                        return Err(h.dom_exception(vm, "DataCloneError", "Unavailable OffscreenCanvas placeholder"));
                    }
                }
                canvas.as_obj().ok_or_else(|| vm.type_error("Corrupt OffscreenCanvas"))
            });
        }
        WireNode::MediaSourceHandle(BridgeWire(bridge)) => {
            let Some(Transfer::Media(bridge)) = bridge.clone() else { return clone_error(cx, "Unavailable transfer") };
            return with_host(cx, |vm, h| {
                if h.try_proto(vm, "MediaSourceHandle").is_none() {
                    return Err(h.dom_exception(vm, "DataCloneError", "MediaSourceHandle is not available in this context"));
                };
                let handle = vm.new_array_buffer(Vec::new());
                crate::html_media::mse_worker::adopt_handle(vm, h, handle, bridge);
                Ok(handle)
            });
        }
        WireNode::WasmModule(ModuleWire(module)) => {
            let module = module.clone();
            return with_host(cx, |vm, h| {
                let here = current_agent(vm, h);
                let module = module.filter(|(_, from)| from.is(&here)).map(|(module, _)| module);
                match module {
                    Some(ClusterObject::SharedArrayBuffer(block)) if isolated(h) => {
                        vm.check_alloc(block.byte_len())?;
                        let obj = vm.new_array_buffer(Vec::new());
                        vm.adopt_shared_block(obj, block);
                        return Ok(obj);
                    }
                    #[cfg(feature = "wasm")]
                    Some(ClusterObject::WasmModule(module)) => if let Ok(module) = module.downcast() {
                        let id = h.fresh_id() as usize;
                        return Ok(h.sub.wasm.alloc_module(vm, id, module));
                    },
                    _ => {}
                }
                Err(h.dom_exception(vm, "DataCloneError", "The object cannot leave its agent cluster"))
            });
        }
        WireNode::Geometry { kind, values } => {
            let obj = crate::cssom_extra::geometry::deserialize(cx, *kind, values)?;
            return obj.as_obj().ok_or_else(|| cx.vm.type_error("Corrupt geometry object"));
        }
        WireNode::CryptoKey(key) => {
            let key = with_host(cx, |vm, h| crate::subtle_js::deserialize_key(vm, h, key))?;
            return key.as_obj().ok_or_else(|| cx.vm.type_error("Corrupt CryptoKey"));
        }
        WireNode::VideoFrame { values, bytes } => {
            let frame = with_host(cx, |vm, h| Ok(crate::webcodecs_media::frame_from_wire(vm, h, values, bytes.clone())))?;
            return frame.and_then(|f| f.as_obj()).ok_or_else(|| cx.vm.type_error("Corrupt video frame"));
        }
        &WireNode::Stream { kind, port } => {
            let ports = ports.get(port..port + kind.ports()).ok_or_else(|| cx.vm.type_error("Corrupt stream ports"))?;
            let stream = stream_transfer::receive(cx, kind, ports)?;
            return stream.as_obj().ok_or_else(|| cx.vm.type_error("Corrupt stream"));
        }
        WireNode::Port(i) => return ports.get(*i).and_then(|p| p.as_obj()).ok_or_else(|| cx.vm.type_error("Corrupt port index")),
    };
    Ok(obj)
}

fn view_buffer(cx: &mut JsContext, objs: &[Option<ObjId>], node: u32) -> JsResult<ObjId> {
    let obj = objs.get(node as usize).copied().flatten();
    match obj {
        Some(b) if cx.vm.object_class(b) == ObjectClass::ArrayBuffer => Ok(b),
        _ => Err(cx.vm.type_error("Corrupt view buffer")),
    }
}

/// The type and data of the event a deserialized message fires: a value that cannot be had
/// here makes it a `messageerror`.
pub(crate) fn message_event(value: JsResult<(JsValue, Vec<JsValue>)>) -> JsResult<(&'static str, JsValue)> {
    match value {
        Ok((data, _)) => Ok(("message", data)),
        Err(JsException::Thrown(_)) => Ok(("messageerror", JsValue::NULL)),
        Err(error) => Err(error),
    }
}

pub(crate) fn deserialize_broadcast(cx: &mut JsContext, payload: &WirePayload) -> JsResult<(&'static str, JsValue, Vec<JsValue>)> {
    let (kind, data) = message_event(deserialize_rooted(cx, Cow::Borrowed(payload), Vec::new()))?;
    cx.root(data);
    Ok((kind, data, Vec::new()))
}

/// Root the event data and release every temporary port pin before dispatch.
pub(crate) fn deserialize_message(cx: &mut JsContext, payload: WirePayload) -> JsResult<(&'static str, JsValue, Vec<JsValue>)> {
    let ids = payload.ports.clone();
    let (kind, data) = message_event(deserialize_wire(cx, payload))?;
    cx.root(data);
    let ports = if kind == "message" {
        with_host(cx, |_, h| Ok(crate::messaging_js::take_ports(h, &ids)))?
    } else { Vec::new() };
    for &port in &ports { cx.root(port); }
    Ok((kind, data, ports))
}

/// Serializes and deserializes in one realm (cross-frame `postMessage`, `structuredClone` with
/// a transfer list): the copy and the transferred ports, still pinned for the caller.
pub(crate) fn clone_with_ports(cx: &mut JsContext<'_>, value: JsValue, transfer: JsValue) -> JsResult<(JsValue, Vec<PortId>)> {
    let payload = serialize_with_transfer(cx, value, transfer, None)?;
    let ids = payload.ports.clone();
    let (copy, _) = deserialize_wire(cx, payload)?;
    Ok((copy, ids))
}
