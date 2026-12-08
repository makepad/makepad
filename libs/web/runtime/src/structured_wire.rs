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
use crate::js_host::{own, prop, with_host, HostClass};
use makepad_js::bigint::JsBigInt;
use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::{Atom, JsContext, JsValue, ObjId, ObjectKind, PropFlags};
use std::collections::HashMap;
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
}

#[derive(Clone, Debug)]
pub enum WireValue {
    Undefined, Null, Bool(bool), Int(i32), Float(f64),
    BigInt { neg: bool, mag_le: Vec<u8> },
    Str(String),
    NodeRef(u32),
}

#[derive(Clone, Debug)]
pub enum WireNode {
    PlainObject(Vec<(String, WireValue)>),
    Array { len: u32, entries: Vec<(u32, WireValue)>, props: Vec<(String, WireValue)> },
    Date(f64),
    RegExp { pattern: String, flags: String },
    BoxedBool(bool), BoxedNumber(f64), BoxedString(String),
    ArrayBuffer(Vec<u8>),
    TypedArray { kind: u8, buffer_node: u32, byte_offset: usize, len: usize },
    DataView { buffer_node: u32, byte_offset: usize, byte_len: usize },
    Map(Vec<(WireValue, WireValue)>),
    Set(Vec<WireValue>),
    Error { kind: String, name: String, message: String, cause: Option<Box<WireValue>> },
    DomException { name: String, message: String },
    Blob { mime: String, bytes: Vec<u8>, file_name: Option<String>, last_modified: Option<i64> },
    Port(usize), // index into WirePayload::ports
}

/// The engine's typed array kinds in their declaration order (`kind as u8` indexes it).
const TYPED_KINDS: [TypedArrayKind; 12] = {
    use TypedArrayKind::*;
    [Int8, Uint8, Uint8Clamped, Int16, Uint16, Int32, Uint32, Float32, Float64, BigInt64, BigUint64, Float16]
};

fn clone_error<T>(cx: &mut JsContext, message: &str) -> JsResult<T> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "DataCloneError", message)))
}

#[derive(Default)]
struct Writer {
    nodes: Vec<WireNode>,
    memo: HashMap<ObjId, u32>,
    /// Transferred buffers, with the node that will take their bytes once committed.
    buffers: Vec<(ObjId, Option<u32>)>,
    ports: Vec<(ObjId, PortId)>,
    bytes: usize,
}

/// What `Writer::object` needs of an object, read before any script can run.
enum Shape {
    Plain, Array(u32), Date(f64), Boxed(JsValue), RegExp, Buffer(usize), Error, Host,
    Typed(TypedArrayKind, ObjId, usize, usize), View(ObjId, usize, usize), Map(bool),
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
            let s = cx.vm.str_of(s).to_string();
            self.add_bytes(cx, s.len())?;
            return Ok(WireValue::Str(s));
        }
        if let Some(b) = v.as_bigint() {
            let big = cx.vm.heap.bigint(b);
            let neg = big.is_negative();
            let hex = if neg { big.neg() } else { big.clone() }.to_string_radix(16);
            let digits: Vec<u8> = hex.bytes().rev().map(|c| (c as char).to_digit(16).unwrap_or(0) as u8).collect();
            let mag_le = digits.chunks(2).map(|p| p[0] | (p.get(1).copied().unwrap_or(0) << 4)).collect();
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
        let window = with_host(cx, |vm, h| Ok(src == vm.global || src == h.frames.root_global_or(vm) || h.frames.by_window.contains_key(&src)))?;
        if window { return clone_error(cx, "Cannot clone Window"); }
        cx.root(v);
        let shape = match &cx.vm.heap.obj(src).kind {
            ObjectKind::Ordinary => Shape::Plain,
            ObjectKind::Array { len, .. } => Shape::Array(*len),
            ObjectKind::Date(ms) => Shape::Date(*ms),
            ObjectKind::BoxedPrimitive(p) => Shape::Boxed(*p),
            ObjectKind::RegExp(_) => Shape::RegExp,
            ObjectKind::ArrayBuffer { data, detached: false } => Shape::Buffer(data.len()),
            ObjectKind::TypedArray { kind, buffer, byte_offset, len } => Shape::Typed(*kind, *buffer, *byte_offset, *len),
            ObjectKind::DataView { buffer, byte_offset, byte_len } => Shape::View(*buffer, *byte_offset, *byte_len),
            ObjectKind::Map(_) => Shape::Map(true),
            ObjectKind::Set(_) => Shape::Map(false),
            ObjectKind::Error => Shape::Error,
            ObjectKind::Host { .. } => Shape::Host,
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
            Shape::Boxed(p) => match () {
                _ if p.is_bool() => WireNode::BoxedBool(p.as_bool().unwrap_or(false)),
                _ if p.is_number() => WireNode::BoxedNumber(p.as_number().unwrap_or(f64::NAN)),
                _ if p.is_string() => WireNode::BoxedString(cx.vm.str_of(p.as_str_id().unwrap()).to_string()),
                _ => return clone_error(cx, "Cannot clone this boxed primitive"),
            },
            Shape::RegExp => {
                let (source, flags) = (prop(cx, v, "source")?, prop(cx, v, "flags")?);
                WireNode::RegExp { pattern: cx.to_string(source)?.to_string(), flags: cx.to_string(flags)?.to_string() }
            }
            Shape::Buffer(len) => {
                if let Some(slot) = self.buffers.iter_mut().find(|(b, _)| *b == src) {
                    slot.1 = Some(idx);
                    WireNode::ArrayBuffer(Vec::new())
                } else {
                    self.add_bytes(cx, len)?;
                    cx.vm.check_alloc(len)?;
                    let ObjectKind::ArrayBuffer { data, .. } = &cx.vm.heap.obj(src).kind else { unreachable!() };
                    WireNode::ArrayBuffer(data.clone())
                }
            }
            Shape::Typed(kind, buffer, byte_offset, len) => {
                let buffer_node = self.buffer_ref(cx, buffer, depth)?;
                WireNode::TypedArray { kind: kind as u8, buffer_node, byte_offset, len }
            }
            Shape::View(buffer, byte_offset, byte_len) => {
                let buffer_node = self.buffer_ref(cx, buffer, depth)?;
                WireNode::DataView { buffer_node, byte_offset, byte_len }
            }
            Shape::Map(is_map) => {
                let (ObjectKind::Map(d) | ObjectKind::Set(d)) = &cx.vm.heap.obj(src).kind else { unreachable!() };
                let entries: Vec<(JsValue, JsValue)> = d.entries.iter().flatten().copied().collect();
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
            Shape::Host => self.host(cx, v, src)?,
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
        let name = prop(cx, v, "name")?;
        let name = name.as_str_id().map_or_else(|| "Error".into(), |s| cx.vm.str_of(s).to_string());
        let message = prop(cx, v, "message")?;
        let message = if message.is_undefined() { String::new() } else { cx.to_string(message)?.to_string() };
        let proto = cx.vm.object_proto(src);
        let dom = with_host(cx, |_, h| Ok(proto == Some(h.protos["DOMException"])))?;
        if dom { return Ok(WireNode::DomException { name, message }); }
        let kind = proto.filter(|p| cx.vm.realm.error_protos.contains(p))
            .and_then(|p| own(cx.vm, p, "name").as_str_id()).map_or_else(|| "Error".into(), |s| cx.vm.str_of(s).to_string());
        let cause = if cx.vm.own_flags(src, Atom::CAUSE).is_some() {
            let c = cx.get_v(v, Atom::CAUSE)?;
            Some(Box::new(self.value(cx, c, depth + 1)?))
        } else { None };
        Ok(WireNode::Error { kind, name, message, cause })
    }

    fn host(&mut self, cx: &mut JsContext, v: JsValue, src: ObjId) -> JsResult<WireNode> {
        if let Some(i) = self.ports.iter().position(|(o, _)| *o == src) { return Ok(WireNode::Port(i)); }
        if crate::messaging_js::port_of(cx, v)?.is_some() {
            return clone_error(cx, "A MessagePort must be in the transfer list");
        }
        let blob = with_host(cx, |vm, h| Ok(h.try_id(vm, v, HostClass::Blob).map(|id| h.host_blobs[&id].clone())))?;
        let Some(b) = blob else { return clone_error(cx, "Cannot clone this host object") };
        self.add_bytes(cx, b.len)?;
        let bytes = b.bytes.get(b.offset..b.offset + b.len).unwrap_or_default().to_vec();
        let last_modified = b.name.is_some().then_some(b.last_modified as i64);
        Ok(WireNode::Blob { mime: b.mime, bytes, file_name: b.name, last_modified })
    }
}

/// HTML StructuredSerializeWithTransfer: `value` into a payload, moving the buffers and ports of
/// `transfer`. `forbid_port` is the port being posted from, which may not travel with its message.
pub(crate) fn serialize_with_transfer(cx: &mut JsContext<'_>, value: JsValue, transfer: JsValue,
    forbid_port: Option<PortId>) -> JsResult<WirePayload> {
    let mark = cx.root_mark();
    cx.root(value);
    cx.root(transfer);
    let result = (|| {
        let mut w = Writer::default();
        if !transfer.is_nullish() {
            crate::web_apis::for_each_iterable(cx, transfer, |cx, item| {
                cx.root(item);
                let Some(src) = item.as_obj() else { return clone_error(cx, "Invalid transferable") };
                if w.buffers.iter().any(|(b, _)| *b == src) || w.ports.iter().any(|(p, _)| *p == src) {
                    return clone_error(cx, "Duplicate transferable");
                }
                if w.buffers.len() + w.ports.len() >= MAX_WIRE_NODES { return clone_error(cx, "Transfer list too large"); }
                if cx.vm.is_transferable_array_buffer(src) {
                    w.buffers.push((src, None));
                    return Ok(());
                }
                match crate::messaging_js::port_of(cx, item)? {
                    Some(Some(id)) if forbid_port != Some(id) => { w.ports.push((src, id)); Ok(()) }
                    Some(Some(_)) => clone_error(cx, "A MessagePort cannot transfer itself"),
                    Some(None) => clone_error(cx, "The MessagePort is detached or closed"),
                    None => clone_error(cx, "Invalid or detached transferable"),
                }
            })?;
        }
        let root = w.value(cx, value, 0)?;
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
        for (src, node) in std::mem::take(&mut w.buffers) {
            let Some(bytes) = cx.vm.take_transferable_array_buffer(src) else { unreachable!() };
            if let Some(i) = node { w.nodes[i as usize] = WireNode::ArrayBuffer(bytes); }
        }
        let ports = with_host(cx, |_, h| Ok(w.ports.iter().map(|&(_, id)| { crate::messaging_js::neuter(h, id); id }).collect::<Vec<_>>()))?;
        Ok(WirePayload { root, nodes: w.nodes, ports })
    })();
    cx.root_reset(mark);
    result
}

/// HTML StructuredDeserializeWithTransfer into the current realm: the value and the ports of the
/// transfer list, in its order. The ports stay pinned until the caller hands them to script
/// (`messaging_js::take_ports` or `unpin`).
pub(crate) fn deserialize_wire(cx: &mut JsContext<'_>, payload: WirePayload) -> JsResult<(JsValue, Vec<JsValue>)> {
    let mark = cx.root_mark();
    let result = deserialize_rooted(cx, payload);
    cx.root_reset(mark);
    result
}

fn deserialize_rooted(cx: &mut JsContext<'_>, payload: WirePayload) -> JsResult<(JsValue, Vec<JsValue>)> {
    let WirePayload { root, mut nodes, ports } = payload;
    let ports = with_host(cx, |vm, h| Ok(ports.iter().map(|&id| crate::messaging_js::adopt_port(vm, h, id)).collect::<Vec<_>>()))?;
    for &p in &ports { cx.root(p); }
    cx.vm.check_alloc(nodes.len().saturating_mul(64))?;
    let mut objs: Vec<Option<ObjId>> = vec![None; nodes.len()];
    // Objects first, views after the buffers they look into.
    for pass in 0..2 {
        for i in 0..nodes.len() {
            let is_view = matches!(nodes[i], WireNode::TypedArray { .. } | WireNode::DataView { .. });
            if is_view != (pass == 1) { continue; }
            let obj = materialize(cx, &mut nodes[i], &objs, &ports)?;
            cx.root(JsValue::from_obj(obj));
            objs[i] = Some(obj);
        }
    }
    let funcs = with_host(cx, |_, h| { let i = h.intrinsics.unwrap(); Ok((i.map_set, i.set_add)) })?;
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
            WireNode::Error { cause: Some(c), .. } => {
                let c = value_of(cx, c, &objs)?;
                cx.vm.define_value(obj, Atom::CAUSE, c, PropFlags::HIDDEN);
            }
            _ => {}
        }
    }
    let value = value_of(cx, &root, &objs)?;
    Ok((value, ports))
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
        WireValue::BigInt { neg, mag_le } => {
            let hex: String = mag_le.iter().rev().map(|b| format!("{b:02x}")).collect();
            let big = JsBigInt::parse_string(&format!("0x{}", if hex.is_empty() { "0" } else { &hex })).unwrap_or(JsBigInt::from_i64(0));
            let v = cx.vm.new_bigint(if *neg { big.neg() } else { big })?;
            cx.root(v)
        }
        WireValue::NodeRef(i) => JsValue::from_obj(objs.get(*i as usize).copied().flatten().ok_or_else(|| cx.vm.type_error("Corrupt structured clone"))?),
    })
}

fn materialize(cx: &mut JsContext, node: &mut WireNode, objs: &[Option<ObjId>], ports: &[JsValue]) -> JsResult<ObjId> {
    let r = &cx.vm.realm;
    let (proto, kind) = match node {
        WireNode::PlainObject(_) => (r.object_proto, ObjectKind::Ordinary),
        WireNode::Array { len, .. } => (r.array_proto, ObjectKind::Array { elements: vec![], len: *len, length_writable: true }),
        WireNode::Date(ms) => (r.date_proto, ObjectKind::Date(*ms)),
        WireNode::BoxedBool(b) => (r.boolean_proto, ObjectKind::BoxedPrimitive(JsValue::from_bool(*b))),
        WireNode::BoxedNumber(n) => (r.number_proto, ObjectKind::BoxedPrimitive(JsValue::number(*n))),
        WireNode::BoxedString(s) => {
            let s = cx.vm.new_string(s);
            (cx.vm.realm.string_proto, ObjectKind::BoxedPrimitive(s))
        }
        WireNode::Map(_) => (r.collection_protos[0], ObjectKind::Map(Default::default())),
        WireNode::Set(_) => (r.collection_protos[1], ObjectKind::Set(Default::default())),
        WireNode::ArrayBuffer(bytes) => {
            cx.vm.check_alloc(bytes.len())?;
            return Ok(cx.vm.new_array_buffer(std::mem::take(bytes)));
        }
        &mut WireNode::TypedArray { kind, buffer_node, byte_offset, len } => {
            let buffer = view_buffer(cx, objs, buffer_node)?;
            let kind = *TYPED_KINDS.get(kind as usize).ok_or_else(|| cx.vm.type_error("Corrupt typed array"))?;
            (cx.vm.realm.typed_protos[kind as usize], ObjectKind::TypedArray { kind, buffer, byte_offset, len })
        }
        &mut WireNode::DataView { buffer_node, byte_offset, byte_len } => {
            let buffer = view_buffer(cx, objs, buffer_node)?;
            (cx.vm.realm.data_view_proto, ObjectKind::DataView { buffer, byte_offset, byte_len })
        }
        WireNode::RegExp { pattern, flags } => {
            let ctor = own(cx.vm, cx.vm.realm.regexp_proto, "constructor");
            let (p, f) = (cx.vm.new_string(pattern), cx.vm.new_string(flags));
            cx.root(p);
            cx.root(f);
            let re = cx.construct(ctor, &[p, f], ctor)?;
            return re.as_obj().ok_or_else(|| cx.vm.type_error("RegExp"));
        }
        WireNode::Error { kind, name, message, .. } => {
            let protos = cx.vm.realm.error_protos.clone();
            let proto = protos.iter().copied()
                .find(|&p| own(cx.vm, p, "name").as_str_id().is_some_and(|s| **cx.vm.str_of(s) == **kind))
                .unwrap_or(protos[0]);
            let o = cx.vm.new_error_with_proto(proto, name, message);
            let n = cx.vm.new_string(name);
            cx.vm.define_value(o, Atom::NAME, n, PropFlags::HIDDEN);
            return Ok(o);
        }
        WireNode::DomException { name, message } => {
            let (name, message) = (name.clone(), message.clone());
            return with_host(cx, |vm, h| match h.dom_exception(vm, &name, &message) {
                makepad_js::JsException::Thrown(v) => Ok(v.as_obj().unwrap()),
                e => Err(e),
            });
        }
        WireNode::Blob { mime, bytes, file_name, last_modified } => {
            let len = bytes.len();
            let data = BlobData { bytes: Arc::new(std::mem::take(bytes)), offset: 0, len, mime: mime.clone(),
                name: file_name.clone(), last_modified: last_modified.unwrap_or(0) as f64 };
            return with_host(cx, |vm, h| Ok(crate::blob_js::alloc_blob(vm, h, data).as_obj().unwrap()));
        }
        WireNode::Port(i) => return ports.get(*i).and_then(|p| p.as_obj()).ok_or_else(|| cx.vm.type_error("Corrupt port index")),
    };
    Ok(cx.vm.alloc_object(Some(proto), kind))
}

fn view_buffer(cx: &mut JsContext, objs: &[Option<ObjId>], node: u32) -> JsResult<ObjId> {
    let obj = objs.get(node as usize).copied().flatten();
    match obj {
        Some(b) if matches!(cx.vm.heap.obj(b).kind, ObjectKind::ArrayBuffer { .. }) => Ok(b),
        _ => Err(cx.vm.type_error("Corrupt view buffer")),
    }
}

/// Serializes and deserializes in one realm (cross-frame `postMessage`, `structuredClone` with
/// a transfer list): the copy and the transferred ports, still pinned for the caller.
pub(crate) fn clone_with_ports(cx: &mut JsContext<'_>, value: JsValue, transfer: JsValue) -> JsResult<(JsValue, Vec<PortId>)> {
    let payload = serialize_with_transfer(cx, value, transfer, None)?;
    let ids = payload.ports.clone();
    let (copy, _) = deserialize_wire(cx, payload)?;
    Ok((copy, ids))
}
