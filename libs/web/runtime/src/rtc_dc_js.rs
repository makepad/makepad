//! `RTCDataChannel` and `RTCDataChannelEvent` delivery, over the engine's SCTP data channels.
//!
//! A channel wrapper is a root while it is not `closed`, so `onmessage` keeps firing on a channel
//! script holds no reference to. `send()` queues on the transport thread at once and counts the
//! bytes into `bufferedAmount` before it returns; messages arrive on the next turn.

use crate::blob_js::{alloc_blob, BlobData};
use crate::events_js::idl;
use crate::js_host::{accessor, arg, method, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, illegal};
use crate::rtc_js::{err_pair, fire, new_target, rtc_err, target, ChannelRec, Owner};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, NativeCallback, ObjId};
use makepad_web_rtc::{DataChannelId, DataChannelInit, DataChannelPayload, DataChannelState, RtcEvent, RtcPeerConnection};

fn chan_this(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| target(vm, h, t, |r, id| r.channels.contains_key(&id)).ok_or_else(|| vm.type_error("Illegal invocation")))
}

fn with_chan<R>(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut Vm, &mut WebHost, u64) -> JsResult<R>) -> JsResult<R> {
    let id = chan_this(cx, t)?;
    with_host(cx, |vm, h| f(vm, h, id))
}

/// The open engine connection a channel belongs to.
fn chan_pc(h: &mut WebHost, id: u64) -> Option<(&mut RtcPeerConnection, DataChannelId)> {
    let c = h.sub.rtc.channels.get(&id)?;
    let (dc, peer) = (c.dc, c.peer);
    let pc = h.sub.rtc.peers.get(&peer).filter(|p| !p.closed)?.pc;
    Some((h.sub.rtc.engine.as_mut()?.peer_mut(pc)?, dc))
}

fn new_channel(vm: &mut Vm, h: &mut WebHost, rec: impl FnOnce(ObjId) -> ChannelRec) -> ObjId {
    let proto = h.protos["RTCDataChannel"];
    let (tid, obj) = new_target(vm, h, proto, Owner::Channel, JsValue::UNDEFINED);
    let rec = rec(obj);
    if let Some(p) = h.sub.rtc.peers.get_mut(&rec.peer) { p.channels.insert(rec.dc, tid); }
    h.sub.rtc.channels.insert(tid, rec);
    obj
}

fn opt_u16(cx: &mut JsContext, o: JsValue, key: &str) -> JsResult<Option<u16>> {
    let v = cx.get_named(o, key)?;
    if v.is_nullish() { Ok(None) } else { Ok(Some(cx.to_number(v)?.clamp(0.0, 65_535.0) as u16)) }
}

/// `pc.createDataChannel(label, init)` on connection wrapper `peer`.
pub(crate) fn create(cx: &mut JsContext, peer: u64, label: JsValue, init: JsValue) -> JsResult<JsValue> {
    let label = cx.to_string(label)?.to_string();
    let mut di = DataChannelInit::default();
    if init.is_object() {
        let o = cx.get_named(init, "ordered")?;
        if !o.is_undefined() { di.ordered = cx.vm.truthy(o); }
        di.max_packet_life_time = opt_u16(cx, init, "maxPacketLifeTime")?;
        di.max_retransmits = opt_u16(cx, init, "maxRetransmits")?;
        let p = cx.get_named(init, "protocol")?;
        if !p.is_undefined() { di.protocol = cx.to_string(p)?.to_string(); }
        let n = cx.get_named(init, "negotiated")?;
        di.negotiated = cx.vm.truthy(n);
        di.id = opt_u16(cx, init, "id")?;
    }
    if label.len() > 65_535 || di.protocol.len() > 65_535 { return Err(cx.vm.type_error("label or protocol longer than 65535 bytes")); }
    with_host(cx, |vm, h| {
        let rec = h.sub.rtc.peers.get(&peer).filter(|p| !p.closed).map(|p| p.pc);
        let Some(pc) = rec.and_then(|pc| h.sub.rtc.engine.as_mut()?.peer_mut(pc)) else {
            return Err(h.dom_exception(vm, "InvalidStateError", "The RTCPeerConnection is closed"));
        };
        let dc = match pc.create_data_channel(label.clone(), di.clone()) { Ok(dc) => dc, Err(e) => return Err(rtc_err(vm, h, e)) };
        let obj = new_channel(vm, h, |obj| ChannelRec {
            obj, peer, dc, label, protocol: di.protocol, ordered: di.ordered, max_life: di.max_packet_life_time,
            max_retransmits: di.max_retransmits, negotiated: di.negotiated, stream_id: if di.negotiated { di.id } else { None },
            state: DataChannelState::Connecting, binary_blob: false, low_threshold: 0,
        });
        Ok(JsValue::from_obj(obj))
    })
}

fn send(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = chan_this(cx, t)?;
    let v = arg(a, 0);
    let payload = if let Some(bytes) = cx.vm.as_bytes_view(v) {
        DataChannelPayload::Binary(bytes.to_vec())
    } else if let Some(bytes) = with_host(cx, |vm, h| Ok(h.try_id(vm, v, HostClass::Blob).map(|b| h.host_blobs[&b].slice_bytes().to_vec())))? {
        DataChannelPayload::Binary(bytes)
    } else {
        DataChannelPayload::Text(cx.to_string(v)?.to_string())
    };
    with_host(cx, |vm, h| {
        if h.sub.rtc.channels[&id].state != DataChannelState::Open {
            return Err(h.dom_exception(vm, "InvalidStateError", "RTCDataChannel is not open"));
        }
        let r = match chan_pc(h, id) {
            Some((pc, dc)) => pc.send_data_channel(dc, payload).map_err(err_pair),
            None => Err(("InvalidStateError", "RTCDataChannel is not open".to_string())),
        };
        match r {
            Ok(()) => Ok(JsValue::UNDEFINED),
            Err(("QuotaExceededError" | "OperationError", m)) => Err(h.dom_exception(vm, "OperationError", &m)),
            Err((n, m)) => Err(h.dom_exception(vm, n, &m)),
        }
    })
}

const HANDLERS: [&str; 6] = ["open", "message", "close", "closing", "error", "bufferedamountlow"];

macro_rules! handlers {
    ($vm:expr, $proto:expr, $($i:literal),+) => {$(
        accessor($vm, $proto, &format!("on{}", HANDLERS[$i]), Some(|cx, t, _| idl(cx, t, HANDLERS[$i], None)),
            Some(|cx, t, a| idl(cx, t, HANDLERS[$i], Some(arg(a, 0)))));
    )+};
}

/// A plain getter over the channel's record.
fn rec_get(cx: &mut JsContext, t: JsValue, f: fn(&mut Vm, &ChannelRec) -> JsValue) -> JsResult<JsValue> {
    with_chan(cx, t, |vm, h, id| Ok(f(vm, &h.sub.rtc.channels[&id])))
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let d = define_interface(vm, h, "RTCDataChannel", "EventTarget", illegal);
    let getters: [(&str, NativeCallback); 8] = [
        ("label", |cx, t, _| rec_get(cx, t, |vm, c| vm.new_string(&c.label))),
        ("protocol", |cx, t, _| rec_get(cx, t, |vm, c| vm.new_string(&c.protocol))),
        ("ordered", |cx, t, _| rec_get(cx, t, |_, c| JsValue::from_bool(c.ordered))),
        ("negotiated", |cx, t, _| rec_get(cx, t, |_, c| JsValue::from_bool(c.negotiated))),
        ("maxPacketLifeTime", |cx, t, _| rec_get(cx, t, |_, c| c.max_life.map_or(JsValue::NULL, |n| JsValue::number(f64::from(n))))),
        ("maxRetransmits", |cx, t, _| rec_get(cx, t, |_, c| c.max_retransmits.map_or(JsValue::NULL, |n| JsValue::number(f64::from(n))))),
        ("id", |cx, t, _| rec_get(cx, t, |_, c| c.stream_id.map_or(JsValue::NULL, |n| JsValue::number(f64::from(n))))),
        ("readyState", |cx, t, _| rec_get(cx, t, |vm, c| vm.new_string(c.state.as_str()))),
    ];
    for (name, get) in getters { accessor(vm, d, name, Some(get), None); }
    accessor(vm, d, "bufferedAmount", Some(|cx, t, _| with_chan(cx, t, |_, h, id| {
        Ok(JsValue::number(chan_pc(h, id).map_or(0, |(pc, dc)| pc.data_channel_buffered_amount(dc)) as f64))
    })), None);
    accessor(vm, d, "bufferedAmountLowThreshold", Some(|cx, t, _| rec_get(cx, t, |_, c| JsValue::number(c.low_threshold as f64))), Some(|cx, t, a| {
        let n = cx.to_number(arg(a, 0))?.clamp(0.0, u32::MAX.into()) as usize;
        with_chan(cx, t, |_, h, id| {
            if let Some(c) = h.sub.rtc.channels.get_mut(&id) { c.low_threshold = n; }
            if let Some((pc, dc)) = chan_pc(h, id) { pc.set_data_channel_buffered_amount_low_threshold(dc, n); }
            Ok(JsValue::UNDEFINED)
        })
    }));
    accessor(vm, d, "binaryType", Some(|cx, t, _| rec_get(cx, t, |vm, c| vm.new_string(if c.binary_blob { "blob" } else { "arraybuffer" }))), Some(|cx, t, a| {
        let v = cx.to_string(arg(a, 0))?.to_string();
        with_chan(cx, t, |vm, h, id| {
            let blob = match v.as_str() { "blob" => true, "arraybuffer" => false, _ => return Err(vm.type_error("binaryType must be 'blob' or 'arraybuffer'")) };
            if let Some(c) = h.sub.rtc.channels.get_mut(&id) { c.binary_blob = blob; }
            Ok(JsValue::UNDEFINED)
        })
    }));
    method(vm, d, "send", 1, send);
    method(vm, d, "close", 0, |cx, t, _| with_chan(cx, t, |_, h, id| {
        let state = h.sub.rtc.channels[&id].state;
        if matches!(state, DataChannelState::Closing | DataChannelState::Closed) { return Ok(JsValue::UNDEFINED); }
        if let Some(c) = h.sub.rtc.channels.get_mut(&id) { c.state = DataChannelState::Closing; }
        if let Some((pc, dc)) = chan_pc(h, id) { pc.close_data_channel(dc); }
        Ok(JsValue::UNDEFINED)
    }));
    handlers!(vm, d, 0, 1, 2, 3, 4, 5);
}

/// Delivers a data channel event of connection wrapper `peer` (whose wrapper is `pc_obj`).
pub(crate) fn deliver(cx: &mut JsContext, peer: u64, pc_obj: ObjId, ev: RtcEvent) -> JsResult<()> {
    match ev {
        RtcEvent::DataChannelOpened { id, label, protocol, stream_id } => {
            // A channel the remote peer opened (ours arrive here too, already wrapped).
            let made = with_host(cx, |vm, h| {
                if let Some(&tid) = h.sub.rtc.peers.get(&peer).and_then(|p| p.channels.get(&id)) {
                    if let Some(c) = h.sub.rtc.channels.get_mut(&tid) { c.stream_id = Some(stream_id); }
                    return Ok(None);
                }
                Ok(Some(new_channel(vm, h, |obj| ChannelRec {
                    obj, peer, dc: id, label, protocol, ordered: true, max_life: None, max_retransmits: None, negotiated: false,
                    stream_id: Some(stream_id), state: DataChannelState::Open, binary_blob: false, low_threshold: 0,
                })))
            })?;
            match made {
                Some(ch) => fire(cx, pc_obj, "datachannel", "RTCDataChannelEvent", &[("channel", JsValue::from_obj(ch))]),
                None => Ok(()),
            }
        }
        RtcEvent::DataChannelState { id, state } => {
            let obj = with_host(cx, |_, h| {
                let Some(&tid) = h.sub.rtc.peers.get(&peer).and_then(|p| p.channels.get(&id)) else { return Ok(None) };
                let Some(c) = h.sub.rtc.channels.get_mut(&tid) else { return Ok(None) };
                let changed = c.state != state;
                c.state = state;
                Ok(changed.then_some(c.obj))
            })?;
            let kind = match state {
                DataChannelState::Open => "open", DataChannelState::Closing => "closing", DataChannelState::Closed => "close",
                DataChannelState::Connecting => return Ok(()),
            };
            match obj { Some(o) => fire(cx, o, kind, "Event", &[]), None => Ok(()) }
        }
        RtcEvent::DataChannelMessage { id, payload } => {
            let msg = with_host(cx, |vm, h| {
                let Some(&tid) = h.sub.rtc.peers.get(&peer).and_then(|p| p.channels.get(&id)) else { return Ok(None) };
                let Some(c) = h.sub.rtc.channels.get(&tid).filter(|c| c.state == DataChannelState::Open) else { return Ok(None) };
                let (obj, blob) = (c.obj, c.binary_blob);
                let data = match payload {
                    DataChannelPayload::Text(s) => vm.new_string(&s),
                    DataChannelPayload::Binary(b) if blob => alloc_blob(vm, h, BlobData::new(b, "")),
                    DataChannelPayload::Binary(b) => JsValue::from_obj(vm.new_array_buffer(b)),
                };
                let (origin, empty, ports) = (vm.new_string(""), vm.new_string(""), JsValue::from_obj(vm.new_array(vec![])));
                Ok(Some((obj, [("data", data), ("origin", origin), ("lastEventId", empty), ("source", JsValue::NULL), ("ports", ports)])))
            })?;
            match msg { Some((o, fields)) => fire(cx, o, "message", "MessageEvent", &fields), None => Ok(()) }
        }
        RtcEvent::DataChannelBufferedAmountLow { id } => {
            let obj = with_host(cx, |_, h| Ok(h.sub.rtc.peers.get(&peer).and_then(|p| p.channels.get(&id)).and_then(|t| h.sub.rtc.channels.get(t)).map(|c| c.obj)))?;
            match obj { Some(o) => fire(cx, o, "bufferedamountlow", "Event", &[]), None => Ok(()) }
        }
        _ => Ok(()),
    }
}
