//! `RTCRtpTransceiver`, `RTCRtpSender` with its `RTCDTMFSender`, and `RTCRtpReceiver`, and their
//! dictionaries.
//!
//! The wrappers are cached in the connection wrapper's `extra` object, so they keep their identity
//! for as long as the connection is reachable.

use crate::events_js::event_handlers;
use crate::js_host::{member, accessor, arg, field, internal, method, own, restricted, host_parts, with_host, Capability, HostClass, WebHost};
use crate::media_devices_js::{sendable_track, stream_id, wrap_track};
use crate::messaging_js::{define_interface, dyn_id, illegal};
use crate::rtc_js::{
    clock_shift, dictionary, extra, fire, flag, live_pc, need_args, new_plain, new_target, one_of, pc_mut, pc_ref, promise_note,
    required, rtc_err, sequence, target, text, unsigned_short, Layer, Owner, RtcClasses, RtcNote,
};
use crate::rtc_peer_js::{chain, peer_this, stats_report};
use crate::rtc_transport_js::transport_obj;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{HostClassId, JsContext, JsValue};
use makepad_web_rtc::{
    Operation, RtcError, RtpCodecCapability, RtpCodecParameters, RtpEncoding, RtpHeaderExtension, RtpParameters, RtpTransceiver, StatsSelector,
    TrackKind, TransceiverDirection, TransceiverInit,
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Part { Transceiver, Sender, Receiver }

impl Part {
    fn key(self) -> char { match self { Part::Transceiver => 'x', Part::Sender => 's', Part::Receiver => 'r' } }
    fn proto(self) -> &'static str { match self { Part::Transceiver => "RTCRtpTransceiver", Part::Sender => "RTCRtpSender", Part::Receiver => "RTCRtpReceiver" } }
    fn class(self, c: RtcClasses) -> HostClassId { match self { Part::Transceiver => c.transceiver, Part::Sender => c.sender, Part::Receiver => c.receiver } }
    fn id(self, t: &RtpTransceiver) -> u64 { match self { Part::Transceiver => t.id, Part::Sender => t.sender.id, Part::Receiver => t.receiver.id } }
}

/// The cached wrapper of connection `tid`'s transceiver, sender or receiver `id`.
pub(crate) fn part_obj(vm: &mut Vm, h: &mut WebHost, tid: u64, part: Part, id: u64) -> JsValue {
    let pc_obj = h.sub.rtc.peers[&tid].obj;
    let cache = extra(vm, pc_obj).as_obj().expect("peer cache");
    let key = format!("{}{id}", part.key());
    let cached = own(vm, cache, &key);
    if cached.is_object() { return cached; }
    let v = new_plain(vm, h, part.proto(), |c| part.class(c), id, vec![JsValue::from_obj(pc_obj)]);
    field(vm, cache, &key, v);
    v
}

/// The connection and the transceiver behind a transceiver, sender or receiver wrapper.
fn part_this(vm: &mut Vm, h: &WebHost, t: JsValue, part: Part) -> JsResult<(u64, RtpTransceiver)> {
    let id = dyn_id(vm, t, part.class(h.sub.rtc.classes.expect("rtc installed")));
    let tid = id.and_then(|_| h.try_id(vm, internal(vm, t, 0), HostClass::EventTargetObj));
    let found = id.zip(tid).and_then(|(id, tid)| {
        let pc = pc_ref(h, tid)?;
        Some((tid, pc.transceivers().iter().chain(pc.removed_transceivers()).find(|x| part.id(x) == id)?.clone()))
    });
    found.ok_or_else(|| vm.type_error("Illegal invocation"))
}

fn with_part<R>(cx: &mut JsContext, t: JsValue, part: Part, f: impl FnOnce(&mut Vm, &mut WebHost, u64, RtpTransceiver) -> JsResult<R>) -> JsResult<R> {
    let (vm, h) = host_parts(cx)?;
    let (tid, tr) = part_this(vm, h, t, part)?;
    f(vm, h, tid, tr)
}

/// Every `MediaStream` argument's id.
fn stream_ids(vm: &mut Vm, h: &WebHost, streams: &[JsValue]) -> JsResult<Vec<String>> {
    streams.iter().map(|&s| stream_id(vm, h, s).ok_or_else(|| vm.type_error("not a MediaStream"))).collect()
}

// ----- Dictionaries -----

const DIRECTIONS: [(&str, TransceiverDirection); 5] = [
    ("sendrecv", TransceiverDirection::SendRecv), ("sendonly", TransceiverDirection::SendOnly), ("recvonly", TransceiverDirection::RecvOnly),
    ("inactive", TransceiverDirection::Inactive), ("stopped", TransceiverDirection::Stopped),
];

fn direction_name(d: TransceiverDirection) -> &'static str { DIRECTIONS.iter().find(|(_, v)| *v == d).map_or("stopped", |(n, _)| n) }

/// An `RTCRtpCodec`.
fn read_codec(cx: &mut JsContext, v: JsValue) -> JsResult<RtpCodecCapability> {
    if !v.is_object() { return Err(cx.vm.type_error("not an RTCRtpCodec")); }
    let channels = member(cx, v, "channels")?;
    // No codec has more channels than a byte counts. None matches 0.
    let channels = if channels.is_undefined() { None } else { Some(u8::try_from(unsigned_short(cx, channels)?).unwrap_or(0)) };
    let rate = required(cx, v, "clockRate")?;
    let clock_rate = cx.to_uint32(rate)?;
    let mime = required(cx, v, "mimeType")?;
    Ok(RtpCodecCapability { mime_type: cx.to_string(mime)?.to_string(), clock_rate, channels, sdp_fmtp_line: text(cx, v, "sdpFmtpLine")? })
}

fn read_number(cx: &mut JsContext, dict: JsValue, key: &str) -> JsResult<Option<f64>> {
    let v = member(cx, dict, key)?;
    if v.is_undefined() { return Ok(None); }
    let n = cx.to_number(v)?;
    restricted(cx, n, false, key).map(Some)
}

/// A `sequence<RTCRtpEncodingParameters>`.
fn read_encodings(cx: &mut JsContext, v: JsValue, key: &str) -> JsResult<Vec<RtpEncoding>> {
    let mut out = Vec::new();
    for e in sequence(cx, v, key)? {
        dictionary(cx, e, "RTCRtpEncodingParameters")?;
        let rid = text(cx, e, "rid")?;
        let active = flag(cx, e, "active")?.unwrap_or(true);
        let codec = member(cx, e, "codec")?;
        let codec = if codec.is_undefined() { None } else { Some(read_codec(cx, codec)?) };
        let bitrate = member(cx, e, "maxBitrate")?;
        let max_bitrate = if bitrate.is_undefined() { None } else { Some(cx.to_uint32(bitrate)?) };
        let max_framerate = read_number(cx, e, "maxFramerate")?;
        out.push(RtpEncoding { rid, active, max_bitrate, max_framerate, scale_resolution_down_by: read_number(cx, e, "scaleResolutionDownBy")?, codec });
    }
    Ok(out)
}

/// An `RTCRtpSendParameters`.
fn read_parameters(cx: &mut JsContext, v: JsValue) -> JsResult<RtpParameters> {
    dictionary(cx, v, "RTCRtpSendParameters")?;
    let mut p = RtpParameters::default();
    let list = required(cx, v, "codecs")?;
    for c in sequence(cx, list, "codecs")? {
        let codec = read_codec(cx, c)?;
        let payload = required(cx, c, "payloadType")?;
        p.codecs.push(RtpCodecParameters { payload_type: cx.to_uint32(payload)? as u8, codec });
    }
    let list = required(cx, v, "headerExtensions")?;
    for e in sequence(cx, list, "headerExtensions")? {
        let id = required(cx, e, "id")?;
        // The engine's ids fit a byte, so that no other one is taken for one of them.
        let id = u8::try_from(unsigned_short(cx, id)?).unwrap_or(0);
        let uri = required(cx, e, "uri")?;
        p.header_extensions.push(RtpHeaderExtension { uri: cx.to_string(uri)?.to_string(), id });
    }
    let rtcp = required(cx, v, "rtcp")?;
    dictionary(cx, rtcp, "RTCRtcpParameters")?;
    p.cname = text(cx, rtcp, "cname")?;
    p.reduced_size = flag(cx, rtcp, "reducedSize")?.unwrap_or(false);
    let list = required(cx, v, "encodings")?;
    p.encodings = read_encodings(cx, list, "encodings")?;
    let id = required(cx, v, "transactionId")?;
    p.transaction_id = cx.to_string(id)?.to_string();
    Ok(p)
}

fn set_text(vm: &mut Vm, o: makepad_js::ObjId, key: &str, v: &str) {
    let v = vm.new_string(v);
    field(vm, o, key, v);
}

/// Makes an array of objects, one filled by `fill` for each of `items`.
fn objects<T>(vm: &mut Vm, items: Vec<T>, fill: impl Fn(&mut Vm, makepad_js::ObjId, T)) -> JsValue {
    let mark = vm.temp_roots.len();
    for item in items {
        let o = vm.new_object();
        vm.temp_roots.push(JsValue::from_obj(o));
        fill(vm, o, item);
    }
    let list = vm.temp_roots.split_off(mark);
    JsValue::from_obj(vm.new_array(list))
}

fn fill_codec(vm: &mut Vm, o: makepad_js::ObjId, c: &RtpCodecCapability) {
    if let Some(n) = c.channels { field(vm, o, "channels", JsValue::from_i32(n.into())); }
    field(vm, o, "clockRate", JsValue::number(c.clock_rate.into()));
    set_text(vm, o, "mimeType", &c.mime_type);
    if let Some(line) = &c.sdp_fmtp_line { set_text(vm, o, "sdpFmtpLine", line); }
}

fn fill_encoding(vm: &mut Vm, o: makepad_js::ObjId, e: RtpEncoding) {
    if let Some(rid) = &e.rid { set_text(vm, o, "rid", rid); }
    field(vm, o, "active", JsValue::from_bool(e.active));
    let numbers = [("maxBitrate", e.max_bitrate.map(f64::from)), ("maxFramerate", e.max_framerate), ("scaleResolutionDownBy", e.scale_resolution_down_by)];
    for (key, v) in numbers {
        if let Some(v) = v { field(vm, o, key, JsValue::number(v)); }
    }
    if let Some(c) = &e.codec {
        let codec = vm.new_object();
        field(vm, o, "codec", JsValue::from_obj(codec));
        fill_codec(vm, codec, c);
    }
}

/// An `RTCRtpSendParameters`, or an `RTCRtpReceiveParameters`, which has less.
fn parameters(vm: &mut Vm, p: RtpParameters, sending: bool) -> JsValue {
    let o = vm.new_object();
    vm.temp_roots.push(JsValue::from_obj(o));
    if sending {
        set_text(vm, o, "transactionId", &p.transaction_id);
        let encodings = objects(vm, p.encodings, fill_encoding);
        field(vm, o, "encodings", encodings);
    }
    let codecs = objects(vm, p.codecs, |vm, o, c| {
        field(vm, o, "payloadType", JsValue::from_i32(c.payload_type.into()));
        fill_codec(vm, o, &c.codec);
    });
    field(vm, o, "codecs", codecs);
    let extensions = objects(vm, p.header_extensions, |vm, o, e| {
        set_text(vm, o, "uri", &e.uri);
        field(vm, o, "id", JsValue::from_i32(e.id.into()));
        field(vm, o, "encrypted", JsValue::FALSE);
    });
    field(vm, o, "headerExtensions", extensions);
    let rtcp = vm.new_object();
    field(vm, o, "rtcp", JsValue::from_obj(rtcp));
    if let Some(cname) = &p.cname { set_text(vm, rtcp, "cname", cname); }
    field(vm, rtcp, "reducedSize", JsValue::from_bool(p.reduced_size));
    vm.temp_roots.pop();
    JsValue::from_obj(o)
}

/// `getCapabilities(kind)` of a sender or receiver: the codecs and extensions offers name.
fn get_capabilities(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    need_args(cx, a, 1)?;
    let kind = match cx.to_string(a[0])?.to_string().as_str() {
        "audio" => TrackKind::Audio, "video" => TrackKind::Video, _ => return Ok(JsValue::NULL),
    };
    let caps = makepad_web_rtc::browser_rtp_capabilities(kind);
    let vm = &mut *cx.vm;
    let o = vm.new_object();
    vm.temp_roots.push(JsValue::from_obj(o));
    let codecs = objects(vm, caps.codecs, |vm, o, c| fill_codec(vm, o, &c));
    field(vm, o, "codecs", codecs);
    let extensions = objects(vm, caps.header_extensions, |vm, o, uri| set_text(vm, o, "uri", uri));
    field(vm, o, "headerExtensions", extensions);
    vm.temp_roots.pop();
    Ok(JsValue::from_obj(o))
}

// ----- Methods of the connection -----

/// `getTransceivers()`, `getSenders()` or `getReceivers()`.
pub(crate) fn part_list(cx: &mut JsContext, t: JsValue, part: Part) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    let (vm, h) = host_parts(cx)?;
    let ids: Vec<u64> = pc_ref(h, tid).map(|p| p.transceivers().iter().map(|x| part.id(x)).collect()).unwrap_or_default();
    let objs = ids.into_iter().map(|id| part_obj(vm, h, tid, part, id)).collect();
    Ok(JsValue::from_obj(vm.new_array(objs)))
}

pub(crate) fn add_track(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    need_args(cx, a, 1)?;
    let (vm, h) = host_parts(cx)?;
    let track = sendable_track(vm, h, a[0]).ok_or_else(|| vm.type_error("addTrack needs a MediaStreamTrack"))?;
    let streams = stream_ids(vm, h, &a[1..])?;
    match live_pc(h, tid).and_then(|pc| pc.add_track(track, streams)) {
        Ok(id) => Ok(part_obj(vm, h, tid, Part::Sender, id)),
        Err(e) => Err(rtc_err(vm, h, e)),
    }
}

pub(crate) fn remove_track(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    need_args(cx, a, 1)?;
    let (vm, h) = host_parts(cx)?;
    let (owner, tr) = part_this(vm, h, a[0], Part::Sender)?;
    let r = live_pc(h, tid).and_then(|pc| {
        if owner != tid { return Err(RtcError::InvalidAccessError("the sender belongs to another connection".into())); }
        pc.remove_track(tr.sender.id)
    });
    r.map(|_| JsValue::UNDEFINED).map_err(|e| rtc_err(vm, h, e))
}

pub(crate) fn add_transceiver(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    need_args(cx, a, 1)?;
    cx.with_temp_roots(|cx| {
        let track = with_host(cx, |vm, h| Ok(sendable_track(vm, h, a[0])))?;
        let kind = match &track {
            Some(track) => Ok(track.kind()),
            None => match &*cx.to_string(a[0])?.to_string() { "audio" => Ok(TrackKind::Audio), "video" => Ok(TrackKind::Video), other => Err(other.to_string()) },
        };
        let dict = arg(a, 1);
        dictionary(cx, dict, "RTCRtpTransceiverInit")?;
        let mut init = TransceiverInit::default();
        let direction = member(cx, dict, "direction")?;
        if !direction.is_undefined() { init.direction = one_of(cx, direction, &DIRECTIONS, "RTCRtpTransceiverDirection")?; }
        let encodings = member(cx, dict, "sendEncodings")?;
        if !encodings.is_undefined() { init.send_encodings = read_encodings(cx, encodings, "sendEncodings")?; }
        let streams = member(cx, dict, "streams")?;
        if !streams.is_undefined() {
            let streams = sequence(cx, streams, "streams")?;
            init.stream_ids = with_host(cx, |vm, h| stream_ids(vm, h, &streams))?;
        }
        let kind = kind.map_err(|s| cx.vm.type_error(&format!("'{s}' is not a kind of track")))?;
        with_host(cx, |vm, h| match live_pc(h, tid).and_then(|pc| pc.add_transceiver_with(kind, track, init)) {
            Ok(id) => Ok(part_obj(vm, h, tid, Part::Transceiver, id)),
            Err(e) => Err(rtc_err(vm, h, e)),
        })
    })
}

// ----- Interfaces -----

fn set_direction(cx: &mut JsContext, t: JsValue, dir: Option<TransceiverDirection>) -> JsResult<JsValue> {
    with_part(cx, t, Part::Transceiver, |vm, h, tid, tr| {
        // `stop()` needs an open connection first, the setter too.
        let r = live_pc(h, tid).and_then(|pc| pc.set_transceiver_direction(tr.id, dir.unwrap_or(TransceiverDirection::Stopped)));
        r.map(|_| JsValue::UNDEFINED).map_err(|e| rtc_err(vm, h, e))
    })
}

fn set_codec_preferences(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (tid, id) = with_part(cx, t, Part::Transceiver, |_, _, tid, tr| Ok((tid, tr.id)))?;
    need_args(cx, a, 1)?;
    let codecs = cx.with_temp_roots(|cx| {
        sequence(cx, a[0], "codecs")?.into_iter().map(|c| read_codec(cx, c)).collect::<JsResult<Vec<_>>>()
    })?;
    with_host(cx, |vm, h| live_pc(h, tid).and_then(|pc| pc.set_codec_preferences(id, codecs)).map(|_| JsValue::UNDEFINED).map_err(|e| rtc_err(vm, h, e)))
}

fn set_parameters(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    Capability::catch(cx, |cx| {
        let (tid, id) = with_part(cx, t, Part::Sender, |_, _, tid, tr| Ok((tid, tr.sender.id)))?;
        need_args(cx, a, 1)?;
        let p = read_parameters(cx, a[0])?;
        with_host(cx, |vm, h| live_pc(h, tid).and_then(|pc| pc.set_sender_parameters(id, p)).map_err(|e| rtc_err(vm, h, e)))?;
        promise_note(cx, |_, _| Ok(JsValue::UNDEFINED))
    })
}

fn replace_track(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    Capability::catch(cx, |cx| {
        let (tid, sender_id) = with_part(cx, t, Part::Sender, |_, _, tid, tr| Ok((tid, tr.sender.id)))?;
        need_args(cx, a, 1)?;
        let track = with_host(cx, |vm, h| {
            if a[0].is_nullish() { return Ok(None); }
            let track = sendable_track(vm, h, a[0]).ok_or_else(|| vm.type_error("replaceTrack needs a MediaStreamTrack or null"))?;
            if let Ok(pc) = live_pc(h, tid) { pc.register_track(&track); }
            Ok(Some(track.id()))
        })?;
        chain(cx, tid, Operation::ReplaceTrack { sender_id, track })
    })
}

/// The `transport` of a sender or receiver: there from the local description on that has it.
fn transport(cx: &mut JsContext, t: JsValue, part: Part) -> JsResult<JsValue> {
    with_part(cx, t, part, |vm, h, tid, tr| {
        if !pc_ref(h, tid).is_some_and(|pc| pc.has_transport(tr.id)) { return Ok(JsValue::NULL); }
        Ok(transport_obj(vm, h, tid, Layer::Dtls))
    })
}

fn synchronization_sources(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    with_part(cx, t, Part::Receiver, |vm, h, tid, tr| {
        let list = pc_ref(h, tid).map(|pc| pc.synchronization_sources(tr.receiver.id)).unwrap_or_default();
        let shift = clock_shift(h);
        Ok(objects(vm, list, |vm, o, s| {
            for (key, v) in [("timestamp", s.timestamp + shift), ("source", s.source.into()), ("rtpTimestamp", s.rtp_timestamp.into())] { field(vm, o, key, JsValue::number(v)); }
            if let Some(level) = s.audio_level { field(vm, o, "audioLevel", JsValue::number(level)); }
        }))
    })
}

// ----- DTMF -----

/// The wrapper of a sender's `RTCDTMFSender`, when script asked for it before.
fn known_dtmf(vm: &mut Vm, h: &WebHost, tid: u64, sender: u64) -> Option<makepad_js::ObjId> {
    let cache = extra(vm, h.sub.rtc.peers.get(&tid)?.obj).as_obj()?;
    own(vm, cache, &format!("d{sender}")).as_obj()
}

/// The `dtmf` of a sender: one object, which has its connection, and `null` for video.
fn dtmf(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    with_part(cx, t, Part::Sender, |vm, h, tid, tr| {
        if tr.kind != TrackKind::Audio { return Ok(JsValue::NULL); }
        if let Some(known) = known_dtmf(vm, h, tid, tr.sender.id) { return Ok(JsValue::from_obj(known)); }
        let pc = h.sub.rtc.peers[&tid].obj;
        let proto = h.proto(vm, "RTCDTMFSender");
        let (id, obj) = new_target(vm, h, proto, Owner::Dtmf, JsValue::from_obj(pc));
        h.sub.rtc.dtmfs.insert(id, (tid, tr.sender.id));
        if let Some(cache) = extra(vm, pc).as_obj() { field(vm, cache, &format!("d{}", tr.sender.id), JsValue::from_obj(obj)); }
        Ok(JsValue::from_obj(obj))
    })
}

/// Runs `f` with the connection and the sender behind an `RTCDTMFSender`.
fn with_dtmf<R>(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut Vm, &mut WebHost, u64, u64) -> JsResult<R>) -> JsResult<R> {
    let (vm, h) = host_parts(cx)?;
    let id = target(vm, h, t, |r, id| r.dtmfs.contains_key(&id)).ok_or_else(|| vm.type_error("Illegal invocation"))?;
    let (tid, sender) = h.sub.rtc.dtmfs[&id];
    f(vm, h, tid, sender)
}

fn insert_dtmf(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_dtmf(cx, t, |_, _, _, _| Ok(()))?;
    need_args(cx, a, 1)?;
    let tones = cx.to_string(a[0])?.to_string();
    let duration = if arg(a, 1).is_undefined() { 100 } else { cx.to_uint32(a[1])? };
    let gap = if arg(a, 2).is_undefined() { 70 } else { cx.to_uint32(a[2])? };
    with_dtmf(cx, t, |vm, h, tid, sender| match live_pc(h, tid).and_then(|pc| pc.insert_dtmf(sender, &tones, duration, gap)) {
        Ok(due) => {
            if due { h.sub.rtc.notes.push_back(RtcNote::Tone(tid, sender)); }
            Ok(JsValue::UNDEFINED)
        }
        Err(e) => Err(rtc_err(vm, h, e)),
    })
}

/// Starts the next tone of a sender and tells script.
pub(crate) fn play_tone(cx: &mut JsContext, tid: u64, sender: u64) -> JsResult<()> {
    let told = with_host(cx, |vm, h| {
        let Some(change) = live_pc(h, tid).ok().and_then(|pc| pc.play_tone(sender)) else { return Ok(None) };
        if let Some(ms) = change.next_in_ms {
            let due = h.clock.now() + f64::from(ms);
            h.sub.rtc.tones.push((due, tid, sender));
        }
        Ok(known_dtmf(vm, h, tid, sender).map(|obj| (obj, vm.new_string(&change.tone))))
    })?;
    told.map_or(Ok(()), |(obj, tone)| fire(cx, obj, "tonechange", "RTCDTMFToneChangeEvent", &[("tone", tone)]))
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let x = define_interface(vm, h, "RTCRtpTransceiver", "", illegal);
    accessor(vm, x, "mid", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |vm, _, _, tr| {
        Ok(tr.mid.map_or(JsValue::NULL, |m| vm.new_string(&m)))
    })), None);
    accessor(vm, x, "direction", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |vm, _, _, tr| Ok(vm.new_string(direction_name(tr.direction))))), Some(|cx, t, a| {
        with_part(cx, t, Part::Transceiver, |_, _, _, _| Ok(()))?;
        // Setting an enumeration to anything else is ignored.
        let wanted = cx.to_string(arg(a, 0))?.to_string();
        let Some((_, direction)) = DIRECTIONS.iter().find(|(n, _)| *n == wanted) else { return Ok(JsValue::UNDEFINED) };
        if *direction == TransceiverDirection::Stopped { return Err(cx.vm.type_error("only stop() stops a transceiver")); }
        set_direction(cx, t, Some(*direction))
    }));
    accessor(vm, x, "currentDirection", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |vm, _, _, tr| {
        Ok(tr.current_direction.map_or(JsValue::NULL, |d| vm.new_string(direction_name(d))))
    })), None);
    accessor(vm, x, "stopped", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |_, _, _, tr| Ok(JsValue::from_bool(tr.stopped)))), None);
    accessor(vm, x, "sender", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |vm, h, tid, tr| Ok(part_obj(vm, h, tid, Part::Sender, tr.sender.id)))), None);
    accessor(vm, x, "receiver", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |vm, h, tid, tr| Ok(part_obj(vm, h, tid, Part::Receiver, tr.receiver.id)))), None);
    method(vm, x, "stop", 0, |cx, t, _| set_direction(cx, t, None));
    method(vm, x, "setCodecPreferences", 1, set_codec_preferences);

    let s = define_interface(vm, h, "RTCRtpSender", "", illegal);
    accessor(vm, s, "track", Some(|cx, t, _| with_part(cx, t, Part::Sender, |vm, h, _, tr| {
        Ok(tr.sender.track.map_or(JsValue::NULL, |t| JsValue::from_obj(wrap_track(vm, h, t, true).1)))
    })), None);
    accessor(vm, s, "transport", Some(|cx, t, _| transport(cx, t, Part::Sender)), None);
    accessor(vm, s, "dtmf", Some(|cx, t, _| dtmf(cx, t)), None);
    method(vm, s, "getParameters", 0, |cx, t, _| with_part(cx, t, Part::Sender, |vm, h, tid, tr| {
        let p = pc_mut(h, tid).and_then(|pc| pc.sender_parameters(tr.sender.id));
        Ok(parameters(vm, p.unwrap_or_default(), true))
    }));
    method(vm, s, "setParameters", 1, set_parameters);
    method(vm, s, "replaceTrack", 1, replace_track);
    method(vm, s, "setStreams", 0, |cx, t, a| with_part(cx, t, Part::Sender, |vm, h, tid, tr| {
        let streams = stream_ids(vm, h, a)?;
        live_pc(h, tid).and_then(|pc| pc.set_streams(tr.sender.id, streams)).map(|_| JsValue::UNDEFINED).map_err(|e| rtc_err(vm, h, e))
    }));
    method(vm, s, "getStats", 0, |cx, t, _| Capability::catch(cx, |cx| {
        let (tid, id) = with_part(cx, t, Part::Sender, |_, _, tid, tr| Ok((tid, tr.sender.id)))?;
        promise_note(cx, move |vm, h| stats_report(vm, h, tid, Some(StatsSelector::Sender(id))))
    }));

    let d = define_interface(vm, h, "RTCDTMFSender", "EventTarget", illegal);
    method(vm, d, "insertDTMF", 1, insert_dtmf);
    event_handlers!(vm, d; "tonechange");
    accessor(vm, d, "canInsertDTMF", Some(|cx, t, _| with_dtmf(cx, t, |_, h, tid, sender| {
        Ok(JsValue::from_bool(pc_ref(h, tid).is_some_and(|pc| pc.can_insert_dtmf(sender))))
    })), None);
    accessor(vm, d, "toneBuffer", Some(|cx, t, _| with_dtmf(cx, t, |vm, h, tid, sender| {
        let tones = pc_ref(h, tid).map(|pc| pc.tone_buffer(sender)).unwrap_or_default();
        Ok(vm.new_string(&tones))
    })), None);

    let r = define_interface(vm, h, "RTCRtpReceiver", "", illegal);
    for proto in [s, r] {
        if let Some(ctor) = own(vm, proto, "constructor").as_obj() { method(vm, ctor, "getCapabilities", 1, get_capabilities); }
    }
    accessor(vm, r, "track", Some(|cx, t, _| with_part(cx, t, Part::Receiver, |vm, h, _, tr| Ok(JsValue::from_obj(wrap_track(vm, h, tr.receiver.track, false).1)))), None);
    accessor(vm, r, "transport", Some(|cx, t, _| transport(cx, t, Part::Receiver)), None);
    accessor(vm, r, "jitterBufferTarget", Some(|cx, t, _| with_part(cx, t, Part::Receiver, |_, _, _, tr| {
        Ok(tr.receiver.jitter_buffer_target.map_or(JsValue::NULL, JsValue::number))
    })), Some(|cx, t, a| {
        with_part(cx, t, Part::Receiver, |_, _, _, _| Ok(()))?;
        let target = if arg(a, 0).is_nullish() { None } else { Some(cx.to_number(a[0])?) };
        if target.is_some_and(|ms| !ms.is_finite()) { return Err(cx.vm.type_error("jitterBufferTarget is not a finite number")); }
        with_part(cx, t, Part::Receiver, |vm, h, tid, tr| {
            let set = pc_mut(h, tid).map_or(Ok(()), |pc| pc.set_jitter_buffer_target(tr.receiver.id, target));
            set.map(|_| JsValue::UNDEFINED).map_err(|e| rtc_err(vm, h, e))
        })
    }));
    method(vm, r, "getParameters", 0, |cx, t, _| with_part(cx, t, Part::Receiver, |vm, h, tid, tr| {
        let p = pc_ref(h, tid).and_then(|pc| pc.receiver_parameters(tr.receiver.id)).unwrap_or_default();
        Ok(parameters(vm, p, false))
    }));
    method(vm, r, "getSynchronizationSources", 0, |cx, t, _| synchronization_sources(cx, t));
    // Nothing here mixes streams, and senders name no contributors that the engine would keep.
    method(vm, r, "getContributingSources", 0, |cx, t, _| with_part(cx, t, Part::Receiver, |vm, _, _, _| Ok(JsValue::from_obj(vm.new_array(vec![])))));
    method(vm, r, "getStats", 0, |cx, t, _| Capability::catch(cx, |cx| {
        let (tid, id) = with_part(cx, t, Part::Receiver, |_, _, tid, tr| Ok((tid, tr.receiver.id)))?;
        promise_note(cx, move |vm, h| stats_report(vm, h, tid, Some(StatsSelector::Receiver(id))))
    }));
}
