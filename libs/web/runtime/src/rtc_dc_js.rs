//! `RTCDataChannel` and `RTCDataChannelEvent` delivery, over the engine's SCTP data channels.
//!
//! A channel wrapper is a root while it is not `closed`, so `onmessage` keeps firing on a channel
//! script holds no reference to. `send()` queues on the transport thread at once and counts the
//! bytes into `bufferedAmount` before it returns; messages arrive on the next turn.

use crate::blob_js::{alloc_blob, BlobData};
use crate::events_js::event_handlers;
use crate::js_host::{member, accessor, arg, method, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, illegal};
use crate::rtc_events_js::rtc_error;
use crate::rtc_js::{
    dictionary, enforce_range, fire, flag, live_pc, need_args, new_target, pc_mut, pc_ref, rtc_err, target, text, ChannelRec, Owner,
};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, NativeCallback, ObjId};
use makepad_web_rtc::{DataChannelId, DataChannelInit, DataChannelMeta, DataChannelPayload, DataChannelState, RtcError, RtcEvent, SctpTransportState};

fn chan_this(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| target(vm, h, t, |r, id| r.channels.contains_key(&id)).ok_or_else(|| vm.type_error("Illegal invocation")))
}

fn with_chan<R>(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut Vm, &mut WebHost, u64) -> JsResult<R>) -> JsResult<R> {
    let id = chan_this(cx, t)?;
    with_host(cx, |vm, h| f(vm, h, id))
}

/// Wraps channel `dc` of connection wrapper `peer`. A channel keeps its connection: that has the
/// values of its attributes.
fn new_channel(vm: &mut Vm, h: &mut WebHost, peer: u64, dc: DataChannelId, state: DataChannelState) -> ObjId {
    let (proto, pc) = (h.proto(vm, "RTCDataChannel"), h.sub.rtc.peers[&peer].obj);
    let (tid, obj) = new_target(vm, h, proto, Owner::Channel, JsValue::from_obj(pc));
    if let Some(p) = h.sub.rtc.peers.get_mut(&peer) { p.channels.insert(dc, tid); }
    h.sub.rtc.channels.insert(tid, ChannelRec { obj, peer, dc, state, binary_blob: false });
    obj
}

fn short(cx: &mut JsContext, init: JsValue, key: &str) -> JsResult<Option<u16>> {
    let v = member(cx, init, key)?;
    if v.is_undefined() { Ok(None) } else { Ok(Some(enforce_range(cx, v, 65_535.0, key)? as u16)) }
}

/// `pc.createDataChannel(label, init)` on connection wrapper `peer`.
pub(crate) fn create(cx: &mut JsContext, peer: u64, a: &[JsValue]) -> JsResult<JsValue> {
    need_args(cx, a, 1)?;
    let label = cx.to_string(a[0])?.to_string();
    let given = arg(a, 1);
    dictionary(cx, given, "RTCDataChannelInit")?;
    let init = DataChannelInit {
        id: short(cx, given, "id")?,
        max_packet_life_time: short(cx, given, "maxPacketLifeTime")?,
        max_retransmits: short(cx, given, "maxRetransmits")?,
        negotiated: flag(cx, given, "negotiated")?.unwrap_or(false),
        ordered: flag(cx, given, "ordered")?.unwrap_or(true),
        protocol: text(cx, given, "protocol")?.unwrap_or_default(),
    };
    with_host(cx, |vm, h| match live_pc(h, peer).and_then(|pc| pc.create_data_channel(label, init)) {
        Ok(dc) => Ok(JsValue::from_obj(new_channel(vm, h, peer, dc, DataChannelState::Connecting))),
        Err(e) => Err(rtc_err(vm, h, e)),
    })
}

fn send(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = chan_this(cx, t)?;
    need_args(cx, a, 1)?;
    let v = a[0];
    let payload = if let Some(bytes) = cx.vm.as_bytes_view(v) {
        DataChannelPayload::Binary(bytes.to_vec())
    } else if let Some(bytes) = with_host(cx, |vm, h| {
        let Some(id) = h.try_id(vm, v, HostClass::Blob) else { return Ok(None) };
        crate::blob_js::blob_bytes(vm, h, &h.host_blobs[&id]).map(|bytes| Some(bytes.into_owned()))
    })? {
        DataChannelPayload::Binary(bytes)
    } else {
        DataChannelPayload::Text(cx.to_string(v)?.to_string())
    };
    let (vm, h) = host_parts(cx)?;
    let c = &h.sub.rtc.channels[&id];
    let (peer, dc, open) = (c.peer, c.dc, c.state == DataChannelState::Open);
    let r = live_pc(h, peer).and_then(|pc| {
        if !open { return Err(RtcError::InvalidStateError("RTCDataChannel is not open".into())); }
        pc.send_data_channel(dc, payload)
    });
    match r {
        Ok(()) => Ok(JsValue::UNDEFINED),
        Err(RtcError::QuotaExceededError(m)) => Err(h.dom_exception(vm, "OperationError", &m)),
        Err(e) => Err(rtc_err(vm, h, e)),
    }
}

/// An attribute that the engine has the value of.
fn meta(cx: &mut JsContext, t: JsValue, f: fn(&mut Vm, &DataChannelMeta) -> JsValue) -> JsResult<JsValue> {
    with_chan(cx, t, |vm, h, id| {
        let c = &h.sub.rtc.channels[&id];
        Ok(pc_ref(h, c.peer).and_then(|pc| pc.data_channel(c.dc)).map_or(JsValue::NULL, |m| f(vm, m)))
    })
}

fn number_or_null(n: Option<u16>) -> JsValue { n.map_or(JsValue::NULL, |n| JsValue::from_i32(n.into())) }

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let d = define_interface(vm, h, "RTCDataChannel", "EventTarget", illegal);
    let getters: [(&str, NativeCallback); 9] = [
        ("label", |cx, t, _| meta(cx, t, |vm, c| vm.new_string(&c.label))),
        ("protocol", |cx, t, _| meta(cx, t, |vm, c| vm.new_string(&c.protocol))),
        ("ordered", |cx, t, _| meta(cx, t, |_, c| JsValue::from_bool(c.ordered))),
        ("negotiated", |cx, t, _| meta(cx, t, |_, c| JsValue::from_bool(c.negotiated))),
        ("maxPacketLifeTime", |cx, t, _| meta(cx, t, |_, c| number_or_null(c.max_packet_life_time))),
        ("maxRetransmits", |cx, t, _| meta(cx, t, |_, c| number_or_null(c.max_retransmits))),
        ("id", |cx, t, _| meta(cx, t, |_, c| number_or_null(c.stream_id))),
        ("readyState", |cx, t, _| with_chan(cx, t, |vm, h, id| Ok(vm.new_string(h.sub.rtc.channels[&id].state.as_str())))),
        ("bufferedAmount", |cx, t, _| meta(cx, t, |_, c| JsValue::number(c.buffered_amount() as f64))),
    ];
    for (name, get) in getters { accessor(vm, d, name, Some(get), None); }
    accessor(vm, d, "bufferedAmountLowThreshold", Some(|cx, t, _| meta(cx, t, |_, c| JsValue::number(c.buffered_amount_low_threshold as f64))), Some(|cx, t, a| {
        let id = chan_this(cx, t)?;
        let n = enforce_range(cx, arg(a, 0), u32::MAX.into(), "bufferedAmountLowThreshold")? as usize;
        let (_, h) = host_parts(cx)?;
        let (peer, dc) = (h.sub.rtc.channels[&id].peer, h.sub.rtc.channels[&id].dc);
        if let Some(pc) = pc_mut(h, peer) { pc.set_data_channel_buffered_amount_low_threshold(dc, n); }
        Ok(JsValue::UNDEFINED)
    }));
    accessor(vm, d, "binaryType", Some(|cx, t, _| with_chan(cx, t, |vm, h, id| Ok(vm.new_string(if h.sub.rtc.channels[&id].binary_blob { "blob" } else { "arraybuffer" })))), Some(|cx, t, a| {
        let v = cx.to_string(arg(a, 0))?.to_string();
        with_chan(cx, t, |_, h, id| {
            // Setting an enumeration to anything else is ignored.
            let blob = match v.as_str() { "blob" => true, "arraybuffer" => false, _ => return Ok(JsValue::UNDEFINED) };
            if let Some(c) = h.sub.rtc.channels.get_mut(&id) { c.binary_blob = blob; }
            Ok(JsValue::UNDEFINED)
        })
    }));
    method(vm, d, "send", 1, send);
    method(vm, d, "close", 0, |cx, t, _| with_chan(cx, t, |_, h, id| {
        let Some(c) = h.sub.rtc.channels.get_mut(&id).filter(|c| !matches!(c.state, DataChannelState::Closing | DataChannelState::Closed)) else { return Ok(JsValue::UNDEFINED) };
        c.state = DataChannelState::Closing;
        let (peer, dc) = (c.peer, c.dc);
        if let Ok(pc) = live_pc(h, peer) { pc.close_data_channel(dc); }
        Ok(JsValue::UNDEFINED)
    }));
    event_handlers!(vm, d; "open", "message", "close", "closing", "error", "bufferedamountlow");
}

/// Delivers a data channel event of connection wrapper `peer` (whose wrapper is `pc_obj`).
pub(crate) fn deliver(cx: &mut JsContext, peer: u64, pc_obj: ObjId, ev: RtcEvent) -> JsResult<()> {
    match ev {
        RtcEvent::DataChannelOpened { id, .. } => {
            // A channel the remote peer opened (ours arrive here too, already wrapped).
            let made = with_host(cx, |vm, h| {
                let known = h.sub.rtc.peers.get(&peer).is_none_or(|p| p.channels.contains_key(&id));
                Ok((!known).then(|| new_channel(vm, h, peer, id, DataChannelState::Open)))
            })?;
            match made {
                Some(ch) => fire(cx, pc_obj, "datachannel", "RTCDataChannelEvent", &[("channel", JsValue::from_obj(ch))]),
                None => Ok(()),
            }
        }
        RtcEvent::DataChannelState { id, state } => {
            let changed = with_host(cx, |vm, h| {
                let Some(p) = h.sub.rtc.peers.get(&peer) else { return Ok(None) };
                let association_lost = p.states.sctp == SctpTransportState::Closed;
                let Some(c) = p.channels.get(&id).and_then(|tid| h.sub.rtc.channels.get_mut(tid)) else { return Ok(None) };
                let was = c.state;
                // The peer's channel is open by its `datachannel` event already; `open` follows
                // unless a handler of that event closed it.
                let fires = if state == DataChannelState::Open {
                    !matches!(was, DataChannelState::Closing | DataChannelState::Closed)
                } else { was != state };
                if !fires { return Ok(None); }
                c.state = state;
                let obj = c.obj;
                // Nobody closed it: the association broke.
                let broke = state == DataChannelState::Closed && association_lost && was != DataChannelState::Closing;
                Ok(Some((obj, broke.then(|| rtc_error(vm, h, "sctp-failure", "the SCTP association ended", &[])))))
            })?;
            let kind = match state {
                DataChannelState::Open => "open", DataChannelState::Closing => "closing", DataChannelState::Closed => "close",
                DataChannelState::Connecting => return Ok(()),
            };
            let Some((obj, error)) = changed else { return Ok(()) };
            if let Some(error) = error { fire(cx, obj, "error", "RTCErrorEvent", &[("error", error)])?; }
            fire(cx, obj, kind, "Event", &[])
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
