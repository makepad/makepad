//! `RTCError` and the events of WebRTC that script can construct: `RTCErrorEvent`,
//! `RTCPeerConnectionIceEvent`, `RTCPeerConnectionIceErrorEvent`, `RTCTrackEvent`,
//! `RTCDataChannelEvent` and `RTCDTMFToneChangeEvent`. Their attributes are read-only slots.

use crate::js_host::{member, arg, own, set_slot, slot_attributes, host_parts, with_host, WebHost};
use crate::messaging_js::{define_interface, dyn_id, new_proto};
use crate::rtc_js::{need_args, nullable_text, one_of, required, sequence, target, text, unsigned_short, RtcClasses};
use makepad_js::error::{JsException, JsResult};
use makepad_js::vm::Vm;
use makepad_js::{HostClassId, JsContext, JsValue, NativeCallback, PropFlags};

/// `RTCErrorDetailType`.
const DETAILS: [(&str, &str); 7] = [
    ("data-channel-failure", "data-channel-failure"), ("dtls-failure", "dtls-failure"), ("fingerprint-failure", "fingerprint-failure"),
    ("sctp-failure", "sctp-failure"), ("sdp-syntax-error", "sdp-syntax-error"),
    ("hardware-encoder-not-available", "hardware-encoder-not-available"), ("hardware-encoder-error", "hardware-encoder-error"),
];
const NUMBERS: [&str; 4] = ["sdpLineNumber", "sctpCauseCode", "receivedAlert", "sentAlert"];

/// An `RTCError` with `detail` and those of `NUMBERS` that are known.
pub(crate) fn rtc_error(vm: &mut Vm, h: &mut WebHost, detail: &str, message: &str, numbers: &[(&str, f64)]) -> JsValue {
    let JsException::Thrown(error) = h.dom_exception(vm, "OperationError", message) else { return JsValue::UNDEFINED };
    let Some(o) = error.as_obj() else { return error };
    vm.temp_roots.push(error);
    let proto = h.proto(vm, "RTCError");
    vm.set_object_proto(o, Some(proto));
    let detail = vm.new_string(detail);
    set_slot(vm, h, o, "errorDetail", detail);
    for name in NUMBERS {
        let known = numbers.iter().find(|(n, _)| *n == name).map_or(JsValue::NULL, |(_, v)| JsValue::number(*v));
        set_slot(vm, h, o, name, known);
    }
    vm.temp_roots.pop();
    error
}

fn error_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "RTCError")?;
    need_args(cx, a, 1)?;
    let detail = required(cx, a[0], "errorDetail")?;
    let detail = one_of(cx, detail, &DETAILS, "RTCErrorDetailType")?;
    let mut numbers = Vec::new();
    for name in NUMBERS {
        let v = member(cx, a[0], name)?;
        if v.is_undefined() { continue; }
        let n = cx.to_uint32(v)?;
        numbers.push((name, if name.ends_with("Alert") { f64::from(n) } else { f64::from(n as i32) }));
    }
    let message = if arg(a, 1).is_undefined() { String::new() } else { cx.to_string(a[1])?.to_string() };
    let (vm, h) = host_parts(cx)?;
    let error = rtc_error(vm, h, detail, &message, &numbers);
    if let Some(o) = error.as_obj() { vm.set_object_proto(o, Some(proto)); }
    Ok(error)
}

/// `new <event class>(type, init)`: the `Event`, with the attributes that `read` takes from the
/// dictionary, which is there when `args` is 2.
pub(crate) fn construct(
    cx: &mut JsContext, a: &[JsValue], args: usize, read: fn(&mut JsContext, JsValue) -> JsResult<Vec<(&'static str, JsValue)>>,
) -> JsResult<JsValue> {
    let class = cx.vm.native_new_target;
    if class.is_undefined() { return Err(cx.vm.type_error("the constructor requires 'new'")); }
    need_args(cx, a, args)?;
    cx.with_temp_roots(|cx| {
        let event = with_host(cx, |vm, h| Ok(own(vm, h.proto(vm, "Event"), "constructor")))?;
        let event = cx.construct(event, &[arg(a, 0), arg(a, 1)], class)?;
        cx.root(event);
        let attributes = read(cx, arg(a, 1))?;
        for (_, v) in &attributes { cx.root(*v); }
        let (vm, h) = host_parts(cx)?;
        let o = event.as_obj().ok_or_else(|| vm.type_error("not an event"))?;
        for (name, v) in attributes { set_slot(vm, h, o, name, v); }
        Ok(event)
    })
}

/// A required member that has to be a host object of `class`.
fn checked_object(cx: &mut JsContext, v: JsValue, key: &str, class: fn(RtcClasses) -> HostClassId) -> JsResult<JsValue> {
    cx.root(v);
    let (vm, h) = host_parts(cx)?;
    let class = class(h.sub.rtc.classes.expect("rtc installed"));
    if dyn_id(vm, v, class).is_some() { Ok(v) } else { Err(vm.type_error(&format!("{key} is of another type"))) }
}

fn string_or_null(cx: &mut JsContext, v: Option<String>) -> JsValue { v.map_or(JsValue::NULL, |s| cx.vm.new_string(&s)) }

fn ice_event(cx: &mut JsContext, init: JsValue) -> JsResult<Vec<(&'static str, JsValue)>> {
    let mut candidate = member(cx, init, "candidate")?;
    if candidate.is_nullish() { candidate = JsValue::NULL; } else { checked_object(cx, candidate, "candidate", |c| c.cand)?; }
    let url = nullable_text(cx, init, "url")?;
    Ok(vec![("candidate", candidate), ("url", string_or_null(cx, url))])
}

fn ice_error_event(cx: &mut JsContext, init: JsValue) -> JsResult<Vec<(&'static str, JsValue)>> {
    let address = nullable_text(cx, init, "address")?;
    let code = required(cx, init, "errorCode")?;
    let code = unsigned_short(cx, code)?;
    let reason = text(cx, init, "errorText")?.unwrap_or_default();
    let port = member(cx, init, "port")?;
    let port = if port.is_nullish() { JsValue::NULL } else { JsValue::from_i32(unsigned_short(cx, port)?.into()) };
    let url = text(cx, init, "url")?.unwrap_or_default();
    let (address, reason, url) = (string_or_null(cx, address), cx.vm.new_string(&reason), cx.vm.new_string(&url));
    Ok(vec![("address", address), ("port", port), ("url", url), ("errorCode", JsValue::from_i32(code.into())), ("errorText", reason)])
}

fn track_event(cx: &mut JsContext, init: JsValue) -> JsResult<Vec<(&'static str, JsValue)>> {
    let receiver = required(cx, init, "receiver")?;
    let receiver = checked_object(cx, receiver, "receiver", |c| c.receiver)?;
    let list = member(cx, init, "streams")?;
    let streams = if list.is_undefined() { Vec::new() } else { sequence(cx, list, "streams")? };
    let track = required(cx, init, "track")?;
    cx.root(track);
    let transceiver = required(cx, init, "transceiver")?;
    let transceiver = checked_object(cx, transceiver, "transceiver", |c| c.transceiver)?;
    let streams = with_host(cx, |vm, h| {
        if crate::media_devices_js::sendable_track(vm, h, track).is_none() { return Err(vm.type_error("track is not a MediaStreamTrack")); }
        if streams.iter().any(|&s| crate::media_devices_js::stream_id(vm, h, s).is_none()) { return Err(vm.type_error("not a MediaStream")); }
        Ok(vm.new_array(streams))
    })?;
    cx.vm.freeze_object(streams);
    Ok(vec![("receiver", receiver), ("track", track), ("streams", JsValue::from_obj(streams)), ("transceiver", transceiver)])
}

fn channel_event(cx: &mut JsContext, init: JsValue) -> JsResult<Vec<(&'static str, JsValue)>> {
    let channel = required(cx, init, "channel")?;
    let known = with_host(cx, |vm, h| Ok(target(vm, h, channel, |r, id| r.channels.contains_key(&id)).is_some()))?;
    if !known { return Err(cx.vm.type_error("channel is not an RTCDataChannel")); }
    Ok(vec![("channel", channel)])
}

fn tone_event(cx: &mut JsContext, init: JsValue) -> JsResult<Vec<(&'static str, JsValue)>> {
    let tone = text(cx, init, "tone")?.unwrap_or_default();
    Ok(vec![("tone", cx.vm.new_string(&tone))])
}

fn error_event(cx: &mut JsContext, init: JsValue) -> JsResult<Vec<(&'static str, JsValue)>> {
    let error = required(cx, init, "error")?;
    with_host(cx, |vm, h| crate::js_host::slot(vm, h, error, "errorDetail"))?;
    Ok(vec![("error", error)])
}

/// The `length` of an interface object: the arguments its constructor has to have.
pub(crate) fn ctor_length(vm: &mut Vm, h: &WebHost, name: &str, args: i32) {
    let length = vm.atoms.intern("length");
    if let Some(ctor) = own(vm, h.proto(vm, name), "constructor").as_obj() {
        vm.define_value(ctor, length, JsValue::from_i32(args), PropFlags(PropFlags::CONFIGURABLE));
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let error = define_interface(vm, h, "RTCError", "DOMException", error_ctor);
    slot_attributes!(vm, error, "errorDetail" "sdpLineNumber" "sctpCauseCode" "receivedAlert" "sentAlert");
    let events: [(&'static str, NativeCallback, i32); 6] = [
        ("RTCPeerConnectionIceEvent", |cx, _, a| construct(cx, a, 1, ice_event), 1),
        ("RTCPeerConnectionIceErrorEvent", |cx, _, a| construct(cx, a, 2, ice_error_event), 2),
        ("RTCTrackEvent", |cx, _, a| construct(cx, a, 2, track_event), 2),
        ("RTCDataChannelEvent", |cx, _, a| construct(cx, a, 2, channel_event), 2),
        ("RTCErrorEvent", |cx, _, a| construct(cx, a, 2, error_event), 2),
        ("RTCDTMFToneChangeEvent", |cx, _, a| construct(cx, a, 1, tone_event), 1),
    ];
    for (name, ctor, args) in events {
        define_interface(vm, h, name, "Event", ctor);
        ctor_length(vm, h, name, args);
    }
    ctor_length(vm, h, "RTCError", 1);
    slot_attributes!(vm, h.proto(vm, "RTCPeerConnectionIceEvent"), "candidate" "url");
    slot_attributes!(vm, h.proto(vm, "RTCPeerConnectionIceErrorEvent"), "address" "port" "url" "errorCode" "errorText");
    slot_attributes!(vm, h.proto(vm, "RTCTrackEvent"), "receiver" "track" "streams" "transceiver");
    slot_attributes!(vm, h.proto(vm, "RTCDataChannelEvent"), "channel");
    slot_attributes!(vm, h.proto(vm, "RTCErrorEvent"), "error");
    slot_attributes!(vm, h.proto(vm, "RTCDTMFToneChangeEvent"), "tone");
}
