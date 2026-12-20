//! Transferable `ReadableStream`, `WritableStream` and `TransformStream`: the Rust side of
//! `stream_transfer.js`, called by structured serialization.
#![forbid(unsafe_code)]
use crate::js_host::{prop, with_host, HostClass};
use crate::transform_stream_js::alloc_pair;
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue, ObjId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind { Readable, Writable, Transform }

impl StreamKind {
    pub(crate) fn ports(self) -> usize { if self == Self::Transform { 2 } else { 1 } }

    pub(crate) fn of(cx: &mut JsContext, v: JsValue) -> JsResult<Option<Self>> {
        with_host(cx, |vm, h| Ok([(HostClass::ReadableStream, Self::Readable), (HostClass::WritableStream, Self::Writable),
            (HostClass::TransformStream, Self::Transform)].into_iter()
            .find(|&(class, _)| h.try_id(vm, v, class).is_some()).map(|(_, kind)| kind)))
    }

    /// The one-way streams `stream` moves, or `None` when one of them is locked.
    pub(crate) fn sides(self, cx: &mut JsContext, stream: JsValue) -> JsResult<Option<[JsValue; 2]>> {
        let sides = match self {
            Self::Transform => [prop(cx, stream, "readable")?, prop(cx, stream, "writable")?],
            _ => [stream, JsValue::UNDEFINED],
        };
        for side in sides.into_iter().filter(|v| !v.is_undefined()) {
            cx.root(side);
            let locked = prop(cx, side, "locked")?;
            if cx.vm.truthy(locked) { return Ok(None); }
        }
        Ok(Some(sides))
    }
}

fn call(cx: &mut JsContext, name: &str, args: &[JsValue]) -> JsResult<JsValue> {
    let source = include_str!("stream_transfer.js");
    let factory = crate::cache_js::compile_function(cx, source, "<stream-transfer>")?;
    let api = cx.call(JsValue::from_obj(factory), JsValue::UNDEFINED, &[])?;
    cx.root(api);
    let f = prop(cx, api, name)?;
    let result = cx.call(f, JsValue::UNDEFINED, args)?;
    Ok(cx.root(result))
}

/// Locks `stream` into a pipe over new channels and returns the ports to move with it.
pub(crate) fn send(cx: &mut JsContext, kind: StreamKind, stream: ObjId) -> JsResult<Vec<JsValue>> {
    let ports = call(cx, "send", &[JsValue::from_obj(stream), JsValue::number(kind as u8 as f64)])?;
    (0..kind.ports()).map(|i| { let port = cx.get_v(ports, makepad_js::Atom::from_index(i as u32).unwrap())?; Ok(cx.root(port)) }).collect()
}

/// The stream of the current window over the ports that arrived for it.
pub(crate) fn receive(cx: &mut JsContext, kind: StreamKind, ports: &[JsValue]) -> JsResult<JsValue> {
    let mut args = vec![JsValue::number(kind as u8 as f64)];
    args.extend_from_slice(ports);
    let made = call(cx, "receive", &args)?;
    if kind != StreamKind::Transform { return Ok(made); }
    let mut sides = [JsValue::UNDEFINED; 2];
    for (i, side) in sides.iter_mut().enumerate() {
        *side = cx.get_v(made, makepad_js::Atom::from_index(i as u32).unwrap())?;
        cx.root(*side);
    }
    with_host(cx, |vm, h| Ok(alloc_pair(vm, h, sides)))
}
