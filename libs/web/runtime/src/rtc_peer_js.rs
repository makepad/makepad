//! `RTCPeerConnection`, `RTCSessionDescription`, `RTCIceCandidate` and `RTCStatsReport`, over
//! `makepad_web_rtc::RtcPeerConnection`.
//!
//! Installed only when `RuntimeConfig::rtc_config` enables WebRTC (otherwise
//! `typeof RTCPeerConnection === "undefined"`). A capture grant affects ICE privacy, not
//! whether the document can receive media or open data channels.
//!
//! `createOffer`, `setLocalDescription`, `addIceCandidate` and the like join the engine's operations
//! chain, whose `RtcEvent::OperationDone` settles their promises. The connection wrapper's `extra`
//! object caches what keeps its identity: transceivers, senders, receivers, transports,
//! descriptions and certificates.

use crate::events_js::event_handlers;
use crate::js_host::{member, accessor, arg, field, internal, method, own, host_parts, with_host, Capability, WebHost};
use crate::media_devices_js::{new_stream_obj, sendable_track, set_stream_tracks, wrap_track};
use crate::messaging_js::{define_interface, dyn_id, illegal, new_proto};
use crate::rtc_events_js::ctor_length;
use crate::rtc_js::{
    dictionary, engine, enforce_range, extra, fire, flag, live_pc, mirror_grants_of, need_args, new_plain, new_target, nullable_text,
    one_of, page_time, pc_ref, promise_note, required, rtc_err, sequence, target, text, unsigned_short, Layer, Owner, PeerRec,
    RtcClasses, RtcNote, States,
};
use crate::rtc_rtp_js::{add_track, add_transceiver, part_list, part_obj, remove_track, Part};
use crate::rtc_transport_js::{certificate_of, fire_at, fire_dtls_error, transport_obj};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, HostClassId, JsContext, JsValue, ObjId, PropFlags};
use makepad_web_rtc::{
    BundlePolicy, CandidateInfo, DataChannelState, IceCandidateInit, IceServerConfig, IceTransportPolicy, OfferOptions, Operation, OperationResult,
    RtcConfiguration, RtcError, RtcEvent, RtcPeerConnection, SdpType, SessionDescription, StatsSelector, StatsValue, TrackId,
};
use makepad_web_types::rtc::WebRtcPolicy;
use std::collections::HashMap;

pub(crate) fn peer_this(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| target(vm, h, t, |r, id| r.peers.contains_key(&id)).ok_or_else(|| vm.type_error("Illegal invocation")))
}

// ----- Configuration -----

const BUNDLE: [(&str, BundlePolicy); 3] = [("balanced", BundlePolicy::Balanced), ("max-compat", BundlePolicy::MaxCompat), ("max-bundle", BundlePolicy::MaxBundle)];
const TRANSPORTS: [(&str, IceTransportPolicy); 2] = [("relay", IceTransportPolicy::Relay), ("all", IceTransportPolicy::All)];

fn name_of<T: PartialEq>(values: &[(&'static str, T)], v: T) -> &'static str { values.iter().find(|(_, x)| *x == v).map_or("", |(n, _)| n) }

fn ice_server(cx: &mut JsContext, s: JsValue) -> JsResult<IceServerConfig> {
    dictionary(cx, s, "RTCIceServer")?;
    let credential = text(cx, s, "credential")?;
    let given = required(cx, s, "urls")?;
    let mut urls = Vec::new();
    match cx.iterable_to_list(given)? {
        Some(list) => for url in list { urls.push(cx.to_string(url)?.to_string()); },
        None => urls.push(cx.to_string(given)?.to_string()),
    }
    Ok(IceServerConfig { urls, username: text(cx, s, "username")?, credential })
}

/// An `RTCConfiguration`, and the wrappers of its certificates. Those stay rooted until the
/// caller's mark is reset.
fn parse_config(cx: &mut JsContext, c: JsValue) -> JsResult<(RtcConfiguration, Vec<JsValue>)> {
    dictionary(cx, c, "RTCConfiguration")?;
    let mut cfg = RtcConfiguration::default();
    let v = member(cx, c, "bundlePolicy")?;
    if !v.is_undefined() { cfg.bundle_policy = one_of(cx, v, &BUNDLE, "RTCBundlePolicy")?; }
    let v = member(cx, c, "certificates")?;
    let certificates = if v.is_undefined() { Vec::new() } else { sequence(cx, v, "certificates")? };
    cfg.certificates = with_host(cx, |vm, h| {
        certificates.iter().map(|&c| certificate_of(vm, h, c).ok_or_else(|| vm.type_error("not an RTCCertificate"))).collect()
    })?;
    let v = member(cx, c, "iceCandidatePoolSize")?;
    if !v.is_undefined() { cfg.ice_candidate_pool_size = enforce_range(cx, v, 255.0, "iceCandidatePoolSize")? as u8; }
    let v = member(cx, c, "iceServers")?;
    if !v.is_undefined() {
        for s in sequence(cx, v, "iceServers")? { cfg.ice_servers.push(ice_server(cx, s)?); }
    }
    let v = member(cx, c, "iceTransportPolicy")?;
    if !v.is_undefined() { cfg.ice_transport_policy = one_of(cx, v, &TRANSPORTS, "RTCIceTransportPolicy")?; }
    let v = member(cx, c, "rtcpMuxPolicy")?;
    if !v.is_undefined() { one_of(cx, v, &[("require", ())], "RTCRtcpMuxPolicy")?; }
    Ok((cfg, certificates))
}

fn pc_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    cx.with_temp_roots(|cx| {
        let proto = new_proto(cx, "RTCPeerConnection")?;
        cx.root(JsValue::from_obj(proto));
        let (cfg, certificates) = parse_config(cx, arg(a, 0))?;
        let (vm, h) = host_parts(cx)?;
        let doc = crate::frames_nav::caller_doc(vm, h).or_else(|| crate::frames_nav::realm_doc(vm, h)).unwrap_or(h.page.doc);
        if !h.is_active_doc(doc) { return Err(h.dom_exception(vm, "InvalidStateError", "The document is not fully active")); }
        let o = h.document_origin(doc).to_string();
        mirror_grants_of(h, &o);
        let pc = match engine(h).create_peer_connection_for(&o, cfg) { Ok(pc) => pc, Err(e) => return Err(rtc_err(vm, h, e)) };
        let cache = vm.new_object();
        let (tid, obj) = new_target(vm, h, proto, Owner::Peer, JsValue::from_obj(cache));
        h.sub.rtc.peers.insert(tid, PeerRec {
            obj, doc, pc, closed: false, states: States::NEW, operations: HashMap::new(), channels: HashMap::new(), remote_streams: HashMap::new(),
        });
        let certificates = vm.new_array(certificates);
        field(vm, cache, "certificates", JsValue::from_obj(certificates));
        Ok(JsValue::from_obj(obj))
    })
}

fn get_configuration(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    let (cfg, certificates) = with_host(cx, |vm, h| {
        let cfg = pc_ref(h, tid).map(|pc| pc.configuration().clone()).unwrap_or_default();
        let cache = extra(vm, h.sub.rtc.peers[&tid].obj).as_obj().expect("peer cache");
        Ok((cfg, own(vm, cache, "certificates")))
    })?;
    cx.with_temp_roots(|cx| {
        let o = cx.vm.new_object();
        cx.root(JsValue::from_obj(o));
        let certificates = cx.iterable_to_list(certificates)?.unwrap_or_default();
        let vm = &mut *cx.vm;
        let mut servers = Vec::new();
        for s in cfg.ice_servers {
            let server = vm.new_object();
            vm.temp_roots.push(JsValue::from_obj(server));
            let urls = s.urls.iter().map(|url| vm.new_string(url)).collect();
            let urls = vm.new_array(urls);
            field(vm, server, "urls", JsValue::from_obj(urls));
            for (key, v) in [("username", s.username), ("credential", s.credential)] {
                if let Some(v) = v { let v = vm.new_string(&v); field(vm, server, key, v); }
            }
            servers.push(JsValue::from_obj(server));
        }
        let (servers, certificates) = (vm.new_array(servers), vm.new_array(certificates));
        field(vm, o, "iceServers", JsValue::from_obj(servers));
        field(vm, o, "certificates", JsValue::from_obj(certificates));
        field(vm, o, "iceCandidatePoolSize", JsValue::from_i32(cfg.ice_candidate_pool_size.into()));
        let names = [("iceTransportPolicy", name_of(&TRANSPORTS, cfg.ice_transport_policy)), ("bundlePolicy", name_of(&BUNDLE, cfg.bundle_policy)), ("rtcpMuxPolicy", "require")];
        for (key, v) in names { let v = vm.new_string(v); field(vm, o, key, v); }
        Ok(JsValue::from_obj(o))
    })
}

// ----- Descriptions and candidates -----

const SDP_TYPES: [(&str, SdpType); 4] = [
    ("offer", SdpType::Offer), ("pranswer", SdpType::Pranswer), ("answer", SdpType::Answer), ("rollback", SdpType::Rollback),
];

/// An `RTCSessionDescriptionInit`. Only a local one may leave its type out.
fn parse_description(cx: &mut JsContext, d: JsValue) -> JsResult<(Option<SdpType>, String)> {
    dictionary(cx, d, "RTCSessionDescriptionInit")?;
    let sdp = text(cx, d, "sdp")?.unwrap_or_default();
    let v = member(cx, d, "type")?;
    Ok((if v.is_undefined() { None } else { Some(one_of(cx, v, &SDP_TYPES, "RTCSdpType")?) }, sdp))
}

fn typed_description(cx: &mut JsContext, d: JsValue) -> JsResult<SessionDescription> {
    let (sdp_type, sdp) = parse_description(cx, d)?;
    let sdp_type = sdp_type.ok_or_else(|| cx.vm.type_error("type is required"))?;
    Ok(SessionDescription { sdp_type, sdp })
}

/// An `RTCSessionDescriptionInit` dictionary (what `createOffer` / `createAnswer` resolve with).
fn desc_init(vm: &mut Vm, d: &SessionDescription) -> JsValue {
    let o = vm.new_object();
    let (t, s) = (vm.new_string(d.sdp_type.as_str()), vm.new_string(&d.sdp));
    field(vm, o, "type", t);
    field(vm, o, "sdp", s);
    JsValue::from_obj(o)
}

fn desc_obj(vm: &mut Vm, h: &mut WebHost, d: &SessionDescription) -> JsValue {
    let slots = vec![vm.new_string(d.sdp_type.as_str()), vm.new_string(&d.sdp)];
    new_plain(vm, h, "RTCSessionDescription", |c| c.desc, 0, slots)
}

/// Attributes of an `RTCIceCandidate` in the order of its slots; `toJSON()` gives the first four.
const CANDIDATE: [&str; 16] = [
    "candidate", "sdpMid", "sdpMLineIndex", "usernameFragment", "foundation", "component", "priority", "address", "protocol", "port", "type",
    "tcpType", "relatedAddress", "relatedPort", "relayProtocol", "url",
];

pub(crate) fn candidate_info_obj(vm: &mut Vm, h: &mut WebHost, c: &CandidateInfo) -> JsValue {
    let (i, f) = (&c.init, &c.fields);
    let mut text = |v: Option<&str>| v.map_or(JsValue::NULL, |v| vm.new_string(v));
    let number = |v: Option<u32>| v.map_or(JsValue::NULL, |v| JsValue::number(v.into()));
    let slots = vec![
        text(Some(&i.candidate)), text(i.sdp_mid.as_deref()), number(i.sdp_mline_index.map(u32::from)), text(i.username_fragment.as_deref()),
        text(f.foundation.as_deref()), text(f.component), number(f.priority), text(f.address.as_deref()), text(f.protocol),
        number(f.port.map(u32::from)), text(f.kind), text(f.tcp_type), text(f.related_address.as_deref()), number(f.related_port.map(u32::from)),
        text(f.relay_protocol), text(f.url.as_deref()),
    ];
    new_plain(vm, h, "RTCIceCandidate", |c| c.cand, 0, slots)
}

fn slot_of(cx: &mut JsContext, t: JsValue, class: fn(RtcClasses) -> HostClassId, i: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let c = class(h.sub.rtc.classes.expect("rtc installed"));
    if dyn_id(vm, t, c).is_none() { return Err(vm.type_error("Illegal invocation")); }
    Ok(internal(vm, t, i))
}

fn to_json(cx: &mut JsContext, t: JsValue, class: fn(RtcClasses) -> HostClassId, names: &[&str]) -> JsResult<JsValue> {
    let mut vals = Vec::new();
    for i in 0..names.len() { vals.push(slot_of(cx, t, class, i)?); }
    let o = cx.vm.new_object();
    for (k, v) in names.iter().zip(vals) { field(cx.vm, o, k, v); }
    Ok(JsValue::from_obj(o))
}

/// A getter for each of `CANDIDATE` (non-capturing closures, one per index).
macro_rules! candidate_attributes {
    ($vm:expr, $proto:expr, $($i:literal)+) => {$(accessor($vm, $proto, CANDIDATE[$i], Some(|cx, t, _| slot_of(cx, t, |c| c.cand, $i)), None);)+};
}

fn install_desc_cand(vm: &mut Vm, h: &mut WebHost) {
    let d = define_interface(vm, h, "RTCSessionDescription", "", |cx, _, a| {
        new_proto(cx, "RTCSessionDescription")?;
        need_args(cx, a, 1)?;
        let d = typed_description(cx, a[0])?;
        with_host(cx, |vm, h| Ok(desc_obj(vm, h, &d)))
    });
    ctor_length(vm, h, "RTCSessionDescription", 1);
    accessor(vm, d, "type", Some(|cx, t, _| slot_of(cx, t, |c| c.desc, 0)), None);
    accessor(vm, d, "sdp", Some(|cx, t, _| slot_of(cx, t, |c| c.desc, 1)), None);
    method(vm, d, "toJSON", 0, |cx, t, _| to_json(cx, t, |c| c.desc, &["type", "sdp"]));

    let c = define_interface(vm, h, "RTCIceCandidate", "", |cx, _, a| {
        new_proto(cx, "RTCIceCandidate")?;
        let init = parse_candidate(cx, arg(a, 0))?;
        let relay = member(cx, arg(a, 0), "relayProtocol")?;
        let relay = if relay.is_nullish() { None } else { Some(one_of(cx, relay, &[("udp", "udp"), ("tcp", "tcp"), ("tls", "tls")], "RTCIceServerTransportProtocol")?) };
        let url = nullable_text(cx, arg(a, 0), "url")?;
        if init.sdp_mid.is_none() && init.sdp_mline_index.is_none() {
            return Err(cx.vm.type_error("RTCIceCandidate needs sdpMid or sdpMLineIndex"));
        }
        let mut info = CandidateInfo::new(init);
        (info.fields.relay_protocol, info.fields.url) = (relay, url);
        with_host(cx, |vm, h| Ok(candidate_info_obj(vm, h, &info)))
    });
    candidate_attributes!(vm, c, 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
    method(vm, c, "toJSON", 0, |cx, t, _| to_json(cx, t, |c| c.cand, &CANDIDATE[..4]));
}

/// An `RTCIceCandidateInit`; without members it is the end of candidates.
fn parse_candidate(cx: &mut JsContext, c: JsValue) -> JsResult<IceCandidateInit> {
    dictionary(cx, c, "RTCIceCandidateInit")?;
    let candidate = text(cx, c, "candidate")?.unwrap_or_default();
    let line = member(cx, c, "sdpMLineIndex")?;
    let sdp_mline_index = if line.is_nullish() { None } else { Some(unsigned_short(cx, line)?) };
    let sdp_mid = nullable_text(cx, c, "sdpMid")?;
    Ok(IceCandidateInit { candidate, sdp_mid, sdp_mline_index, username_fragment: nullable_text(cx, c, "usernameFragment")? })
}

// ----- JSEP operations -----

/// Adds an operation to the connection's chain. Its promise settles with `RtcEvent::OperationDone`.
pub(crate) fn chain(cx: &mut JsContext, tid: u64, operation: Operation) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| live_pc(h, tid).and_then(|pc| pc.chain(operation)).map_err(|e| rtc_err(vm, h, e)))?;
    let cap = Capability::new(cx)?;
    let (_, h) = host_parts(cx)?;
    if let Some(p) = h.sub.rtc.peers.get_mut(&tid) { p.operations.insert(id, cap); }
    Ok(cap.value())
}

/// A promise method with its legacy overload: from `callbacks + 2` arguments on, the two at
/// `callbacks` hear the end, and the promise only says that it began.
fn jsep(cx: &mut JsContext, a: &[JsValue], callbacks: usize, f: impl FnOnce(&mut JsContext) -> JsResult<JsValue>) -> JsResult<JsValue> {
    if a.len() <= callbacks.max(1) { return Capability::catch(cx, f); }
    Capability::catch(cx, |cx| {
        for i in [callbacks, callbacks + 1] {
            if !cx.vm.is_callable(arg(a, i)) { return Err(cx.vm.type_error("not a callback")); }
        }
        let promise = Capability::catch(cx, f)?;
        cx.root(promise);
        let then = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).promise_then))?;
        cx.call(JsValue::from_obj(then), promise, &a[callbacks..callbacks + 2])?;
        Capability::from_result(cx, Ok(JsValue::UNDEFINED))
    })
}

fn create_offer(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    jsep(cx, a, 0, |cx| {
        let tid = peer_this(cx, t)?;
        let given = arg(a, if a.len() > 1 { 2 } else { 0 });
        dictionary(cx, given, "RTCOfferOptions")?;
        let options = OfferOptions {
            ice_restart: flag(cx, given, "iceRestart")?.unwrap_or(false),
            offer_to_receive_audio: flag(cx, given, "offerToReceiveAudio")?,
            offer_to_receive_video: flag(cx, given, "offerToReceiveVideo")?,
        };
        chain(cx, tid, Operation::CreateOffer(options))
    })
}

fn create_answer(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    jsep(cx, a, 0, |cx| {
        let tid = peer_this(cx, t)?;
        if a.len() == 1 { dictionary(cx, a[0], "RTCAnswerOptions")?; }
        chain(cx, tid, Operation::CreateAnswer)
    })
}

fn set_local_description(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    jsep(cx, a, 1, |cx| {
        let tid = peer_this(cx, t)?;
        let (sdp_type, sdp) = parse_description(cx, arg(a, 0))?;
        chain(cx, tid, Operation::SetLocalDescription { sdp_type, sdp })
    })
}

fn set_remote_description(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    jsep(cx, a, 1, |cx| {
        let tid = peer_this(cx, t)?;
        need_args(cx, a, 1)?;
        let d = typed_description(cx, a[0])?;
        chain(cx, tid, Operation::SetRemoteDescription(d))
    })
}

fn add_ice_candidate(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    jsep(cx, a, 1, |cx| {
        let tid = peer_this(cx, t)?;
        let c = parse_candidate(cx, arg(a, 0))?;
        chain(cx, tid, Operation::AddIceCandidate(c))
    })
}

fn close_pc(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    let (_, h) = host_parts(cx)?;
    close_peer(&mut h.sub.rtc, tid);
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn close_peer(r: &mut crate::rtc_js::RtcHostState, tid: u64) {
    let Some(p) = r.peers.get_mut(&tid).filter(|p| !p.closed) else { return };
    p.closed = true;
    p.states.close();
    // What was still to be done never settles.
    p.operations.clear();
    let (pc, channels): (u64, Vec<u64>) = (p.pc, p.channels.values().copied().collect());
    // `close()` ends its receivers and channels without firing events.
    let mut remote = Vec::new();
    if let Some(pc) = r.engine.as_mut().and_then(|e| e.peer_mut(pc)) {
        remote = pc.transceivers().iter().map(|x| x.receiver.track.id()).collect();
        pc.close();
    }
    for id in remote.iter().filter_map(|t| r.track_ids.get(t)) {
        if let Some(t) = r.tracks.get_mut(id) { t.ended_seen = true; }
    }
    for c in channels { if let Some(c) = r.channels.get_mut(&c) { c.state = DataChannelState::Closed; } }
    r.notes.retain(|n| !matches!(n, RtcNote::Peer(id, _) | RtcNote::Tone(id, _) if *id == tid));
    r.tones.retain(|&(_, peer, _)| peer != tid);
}

// ----- Stats -----

/// An `RTCStatsReport` of connection `tid`, or of one of its senders or receivers.
pub(crate) fn stats_report(vm: &mut Vm, h: &mut WebHost, tid: u64, selector: Option<StatsSelector>) -> Result<JsValue, RtcError> {
    let entries = pc_ref(h, tid).map(|pc| pc.stats(selector)).unwrap_or_default();
    // What was read of the connection itself was read now.
    let shift = entries.iter().map(|e| e.timestamp).reduce(f64::max).map_or(0.0, |now| page_time(h) - now);
    let mark = vm.temp_roots.len();
    for e in entries {
        let o = vm.new_object();
        vm.temp_roots.push(JsValue::from_obj(o));
        for (key, v) in [("id", e.id.as_str()), ("type", e.kind)] { let v = vm.new_string(v); field(vm, o, key, v); }
        field(vm, o, "timestamp", JsValue::number(e.timestamp + shift));
        for (key, v) in e.members {
            let v = match v { StatsValue::Number(n) if key.ends_with("Timestamp") => StatsValue::Number(n + shift), v => v };
            let v = match v { StatsValue::Bool(b) => JsValue::from_bool(b), StatsValue::Number(n) => JsValue::number(n), StatsValue::Text(s) => vm.new_string(&s) };
            field(vm, o, key, v);
        }
    }
    let items = vm.temp_roots.split_off(mark);
    Ok(new_plain(vm, h, "RTCStatsReport", |c| c.stats, tid, items))
}

fn get_stats(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    Capability::catch(cx, |cx| {
        let tid = peer_this(cx, t)?;
        let of = arg(a, 0);
        let selector = with_host(cx, |vm, h| {
            if of.is_nullish() { return Ok(None); }
            let track = sendable_track(vm, h, of).ok_or_else(|| vm.type_error("not a MediaStreamTrack"))?;
            pc_ref(h, tid).map(|pc| pc.stats_selector(track.id())).transpose().map_err(|e| rtc_err(vm, h, e))
        })?;
        promise_note(cx, |vm, h| stats_report(vm, h, tid, selector))
    })
}

/// The report's entries as `(id, stats object)`.
fn report_items(cx: &mut JsContext, t: JsValue) -> JsResult<Vec<(String, JsValue)>> {
    let items = with_host(cx, |vm, h| {
        let c = h.sub.rtc.classes.expect("rtc installed").stats;
        if dyn_id(vm, t, c).is_none() { return Err(vm.type_error("Illegal invocation")); }
        Ok(vm.host_internal(t.as_obj().expect("checked")).unwrap_or_default().to_vec())
    })?;
    // The report object (traced, `this`) holds every item, so the reads below allocate safely.
    let mut out = Vec::with_capacity(items.len());
    for v in items {
        let id = cx.get_named(v, "id")?;
        out.push((cx.to_string(id)?.to_string(), v));
    }
    Ok(out)
}

/// `keys()` (0), `values()` (1) or `entries()` (2) as an array iterator.
fn report_iter(cx: &mut JsContext, t: JsValue, which: u8) -> JsResult<JsValue> {
    let items = report_items(cx, t)?;
    let list: Vec<JsValue> = items.into_iter().map(|(k, v)| match which {
        0 => cx.vm.new_string(&k),
        1 => v,
        _ => { let key = cx.vm.new_string(&k); JsValue::from_obj(cx.vm.new_array(vec![key, v])) }
    }).collect();
    let arr = JsValue::from_obj(cx.vm.new_array(list));
    cx.with_temp_roots(|cx| {
        cx.root(arr);
        let f = cx.get_named(arr, "values")?;
        cx.call(f, arr, &[])
    })
}

fn install_stats(vm: &mut Vm, h: &mut WebHost) {
    let r = define_interface(vm, h, "RTCStatsReport", "", illegal);
    accessor(vm, r, "size", Some(|cx, t, _| Ok(JsValue::number(report_items(cx, t)?.len() as f64))), None);
    method(vm, r, "get", 1, |cx, t, a| {
        let k = cx.to_string(arg(a, 0))?.to_string();
        Ok(report_items(cx, t)?.into_iter().find(|(id, _)| *id == k).map_or(JsValue::UNDEFINED, |(_, v)| v))
    });
    method(vm, r, "has", 1, |cx, t, a| {
        let k = cx.to_string(arg(a, 0))?.to_string();
        Ok(JsValue::from_bool(report_items(cx, t)?.iter().any(|(id, _)| *id == k)))
    });
    method(vm, r, "forEach", 1, |cx, t, a| {
        let (cb, this) = (arg(a, 0), arg(a, 1));
        for (k, v) in report_items(cx, t)? {
            let key = cx.vm.new_string(&k);
            cx.call(cb, this, &[v, key, t])?;
        }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, r, "keys", 0, |cx, t, _| report_iter(cx, t, 0));
    method(vm, r, "values", 0, |cx, t, _| report_iter(cx, t, 1));
    method(vm, r, "entries", 0, |cx, t, _| report_iter(cx, t, 2));
    let entries = own(vm, r, "entries");
    vm.define_value(r, Atom::SYM_ITERATOR, entries, PropFlags::HIDDEN);
}

// ----- RTCPeerConnection -----

/// A state as the last event told it.
fn state_str(cx: &mut JsContext, t: JsValue, f: fn(&States) -> &'static str) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    with_host(cx, |vm, h| Ok(vm.new_string(f(&h.sub.rtc.peers[&tid].states))))
}

#[derive(Clone, Copy)]
enum Side { Local, Remote }
#[derive(Clone, Copy, PartialEq)]
enum Stage { Current, Pending }

impl Side {
    fn description(self, pc: &RtcPeerConnection, stage: Stage) -> Option<&SessionDescription> {
        match (self, stage) {
            (Side::Local, Stage::Current) => pc.current_local_description(),
            (Side::Local, Stage::Pending) => pc.pending_local_description(),
            (Side::Remote, Stage::Current) => pc.current_remote_description(),
            (Side::Remote, Stage::Pending) => pc.pending_remote_description(),
        }
    }

    fn cache_key(self, stage: Stage) -> &'static str {
        match (self, stage) {
            (Side::Local, Stage::Current) => "currentLocal", (Side::Local, Stage::Pending) => "pendingLocal",
            (Side::Remote, Stage::Current) => "currentRemote", (Side::Remote, Stage::Pending) => "pendingRemote",
        }
    }
}

/// A description attribute; without a stage, the pending one before the current one. The object stays
/// the same for as long as the description does, also when that goes from pending to current.
fn description(cx: &mut JsContext, t: JsValue, side: Side, stage: Option<Stage>) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    let (vm, h) = host_parts(cx)?;
    let Some(pc) = pc_ref(h, tid) else { return Ok(JsValue::NULL) };
    let pending = side.description(pc, Stage::Pending).is_some();
    let stage = stage.unwrap_or(if pending { Stage::Pending } else { Stage::Current });
    let Some(d) = side.description(pc, stage).cloned() else { return Ok(JsValue::NULL) };
    let cache = extra(vm, h.sub.rtc.peers[&tid].obj).as_obj().expect("peer cache");
    let other = if stage == Stage::Pending { Stage::Current } else { Stage::Pending };
    for from in [stage, other] {
        let known = own(vm, cache, side.cache_key(from));
        let is = |i, s: &str| internal(vm, known, i).as_str_id().is_some_and(|id| *vm.str_of(id) == *s);
        if known.is_object() && is(0, d.sdp_type.as_str()) && is(1, &d.sdp) {
            field(vm, cache, side.cache_key(stage), known);
            return Ok(known);
        }
    }
    let v = desc_obj(vm, h, &d);
    field(vm, cache, side.cache_key(stage), v);
    Ok(v)
}

fn install_pc(vm: &mut Vm, h: &mut WebHost) {
    let p = define_interface(vm, h, "RTCPeerConnection", "EventTarget", pc_ctor);
    if let Some(ctor) = own(vm, p, "constructor").as_obj() {
        method(vm, ctor, "generateCertificate", 1, crate::rtc_transport_js::generate_certificate);
    }
    method(vm, p, "createOffer", 0, create_offer);
    method(vm, p, "createAnswer", 0, create_answer);
    method(vm, p, "setLocalDescription", 0, set_local_description);
    method(vm, p, "setRemoteDescription", 1, set_remote_description);
    method(vm, p, "addIceCandidate", 0, add_ice_candidate);
    method(vm, p, "getStats", 0, get_stats);
    method(vm, p, "close", 0, |cx, t, _| close_pc(cx, t));
    method(vm, p, "createDataChannel", 1, |cx, t, a| {
        let tid = peer_this(cx, t)?;
        crate::rtc_dc_js::create(cx, tid, a)
    });
    method(vm, p, "addTrack", 1, add_track);
    method(vm, p, "removeTrack", 1, remove_track);
    method(vm, p, "addTransceiver", 1, add_transceiver);
    method(vm, p, "getTransceivers", 0, |cx, t, _| part_list(cx, t, Part::Transceiver));
    method(vm, p, "getSenders", 0, |cx, t, _| part_list(cx, t, Part::Sender));
    method(vm, p, "getReceivers", 0, |cx, t, _| part_list(cx, t, Part::Receiver));
    method(vm, p, "restartIce", 0, |cx, t, _| {
        let tid = peer_this(cx, t)?;
        let (_, h) = host_parts(cx)?;
        if let Ok(pc) = live_pc(h, tid) { pc.restart_ice(); }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, p, "getConfiguration", 0, |cx, t, _| get_configuration(cx, t));
    method(vm, p, "setConfiguration", 0, |cx, t, a| {
        let tid = peer_this(cx, t)?;
        let (cfg, _) = cx.with_temp_roots(|cx| parse_config(cx, arg(a, 0)))?;
        with_host(cx, |vm, h| live_pc(h, tid).and_then(|pc| pc.set_configuration(cfg)).map(|_| JsValue::UNDEFINED).map_err(|e| rtc_err(vm, h, e)))
    });
    accessor(vm, p, "signalingState", Some(|cx, t, _| {
        let tid = peer_this(cx, t)?;
        with_host(cx, |vm, h| Ok(vm.new_string(pc_ref(h, tid).map_or("closed", |p| p.signaling_state().as_str()))))
    }), None);
    accessor(vm, p, "iceGatheringState", Some(|cx, t, _| state_str(cx, t, |s| s.gathering.as_str())), None);
    accessor(vm, p, "iceConnectionState", Some(|cx, t, _| state_str(cx, t, |s| s.ice.as_str())), None);
    accessor(vm, p, "connectionState", Some(|cx, t, _| state_str(cx, t, |s| s.connection.as_str())), None);
    accessor(vm, p, "localDescription", Some(|cx, t, _| description(cx, t, Side::Local, None)), None);
    accessor(vm, p, "remoteDescription", Some(|cx, t, _| description(cx, t, Side::Remote, None)), None);
    accessor(vm, p, "currentLocalDescription", Some(|cx, t, _| description(cx, t, Side::Local, Some(Stage::Current))), None);
    accessor(vm, p, "currentRemoteDescription", Some(|cx, t, _| description(cx, t, Side::Remote, Some(Stage::Current))), None);
    accessor(vm, p, "pendingLocalDescription", Some(|cx, t, _| description(cx, t, Side::Local, Some(Stage::Pending))), None);
    accessor(vm, p, "pendingRemoteDescription", Some(|cx, t, _| description(cx, t, Side::Remote, Some(Stage::Pending))), None);
    accessor(vm, p, "canTrickleIceCandidates", Some(|cx, t, _| {
        let tid = peer_this(cx, t)?;
        with_host(cx, |_, h| Ok(pc_ref(h, tid).and_then(|p| p.can_trickle_ice_candidates()).map_or(JsValue::NULL, JsValue::from_bool)))
    }), None);
    accessor(vm, p, "sctp", Some(|cx, t, _| {
        let tid = peer_this(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        if !pc_ref(h, tid).is_some_and(|pc| pc.sctp_transport().is_some()) { return Ok(JsValue::NULL); }
        Ok(transport_obj(vm, h, tid, Layer::Sctp))
    }), None);
    event_handlers!(vm, p; "negotiationneeded", "signalingstatechange", "icegatheringstatechange", "iceconnectionstatechange",
        "connectionstatechange", "icecandidate", "icecandidateerror", "track", "datachannel");
}

// ----- Events -----

/// Puts a receiver's track into the streams its description names. Gives the streams that had to be
/// told, as script may know them from an earlier description.
fn join_streams(vm: &mut Vm, h: &mut WebHost, tid: u64, track: TrackId, stream_ids: &[String]) -> Vec<(ObjId, JsValue)> {
    let Some(track) = pc_ref(h, tid).and_then(|pc| pc.track_by_id(track)) else { return Vec::new() };
    let (wrapper, obj) = wrap_track(vm, h, track, false);
    let mut told = Vec::new();
    for sid in stream_ids {
        match h.sub.rtc.peers[&tid].remote_streams.get(sid).copied() {
            Some(stream) => {
                let mut tids = h.sub.rtc.streams.get(&stream).map(|s| s.tracks.clone()).unwrap_or_default();
                if !tids.contains(&wrapper) {
                    tids.push(wrapper);
                    set_stream_tracks(vm, h, stream, tids);
                    if let Some(s) = h.sub.rtc.streams.get(&stream) { told.push((s.obj, JsValue::from_obj(obj))); }
                }
            }
            None => {
                let proto = h.proto(vm, "MediaStream");
                let (stream, _) = new_stream_obj(vm, h, proto, sid.clone(), vec![wrapper]);
                if let Some(p) = h.sub.rtc.peers.get_mut(&tid) { p.remote_streams.insert(sid.clone(), stream); }
            }
        }
    }
    told
}

/// Takes a receiver's track out of the streams its description no longer names, and gives those that
/// had it.
fn leave_streams(vm: &mut Vm, h: &mut WebHost, tid: u64, track: TrackId, stream_ids: &[String]) -> Vec<(ObjId, JsValue)> {
    let Some(&wrapper) = h.sub.rtc.track_ids.get(&track) else { return Vec::new() };
    let obj = JsValue::from_obj(h.sub.rtc.tracks[&wrapper].obj);
    let mut told = Vec::new();
    for sid in stream_ids {
        let Some(&stream) = h.sub.rtc.peers.get(&tid).and_then(|p| p.remote_streams.get(sid)) else { continue };
        let Some((stream_obj, mut tids)) = h.sub.rtc.streams.get(&stream).map(|s| (s.obj, s.tracks.clone())) else { continue };
        if !tids.contains(&wrapper) { continue; }
        tids.retain(|t| *t != wrapper);
        set_stream_tracks(vm, h, stream, tids);
        told.push((stream_obj, obj));
    }
    told
}

fn fire_at_streams(cx: &mut JsContext, kind: &str, told: Vec<(ObjId, JsValue)>) -> JsResult<()> {
    cx.with_temp_roots(|cx| {
        for (stream, track) in &told { cx.root(JsValue::from_obj(*stream)); cx.root(*track); }
        for (stream, track) in told { fire(cx, stream, kind, "MediaStreamTrackEvent", &[("track", track)])?; }
        Ok(())
    })
}

/// The `track` event's fields: the receiver's track, its remote streams, and the transceiver and
/// receiver wrappers.
fn track_fields(vm: &mut Vm, h: &mut WebHost, tid: u64, transceiver: u64, stream_ids: &[String]) -> Option<Vec<(&'static str, JsValue)>> {
    let tr = pc_ref(h, tid)?.transceivers().iter().find(|x| x.id == transceiver)?.clone();
    let track = JsValue::from_obj(wrap_track(vm, h, tr.receiver.track.clone(), false).1);
    let mut streams = Vec::new();
    for sid in stream_ids {
        let stream = h.sub.rtc.peers[&tid].remote_streams.get(sid);
        streams.extend(stream.and_then(|s| h.sub.rtc.streams.get(s)).map(|s| JsValue::from_obj(s.obj)));
    }
    let streams = vm.new_array(streams);
    vm.freeze_object(streams);
    vm.temp_roots.push(JsValue::from_obj(streams));
    let receiver = part_obj(vm, h, tid, Part::Receiver, tr.receiver.id);
    let transceiver = part_obj(vm, h, tid, Part::Transceiver, tr.id);
    vm.temp_roots.pop();
    Some(vec![("receiver", receiver), ("track", track), ("streams", JsValue::from_obj(streams)), ("transceiver", transceiver)])
}

/// Delivers one engine event of connection `tid` (skipped once script closed it).
pub(crate) fn deliver_peer_event(cx: &mut JsContext, tid: u64, ev: RtcEvent) -> JsResult<()> {
    let Some(obj) = with_host(cx, |_, h| Ok(h.sub.rtc.peers.get(&tid).filter(|p| !p.closed).map(|p| p.obj)))? else { return Ok(()) };
    let told = |cx: &mut JsContext, f: &dyn Fn(&mut States)| with_host(cx, |_, h| {
        if let Some(p) = h.sub.rtc.peers.get_mut(&tid) { f(&mut p.states); }
        Ok(())
    });
    let simple = |cx: &mut JsContext, kind| fire(cx, obj, kind, "Event", &[]);
    match ev {
        RtcEvent::NegotiationNeeded => {
            let needed = with_host(cx, |_, h| Ok(live_pc(h, tid).is_ok_and(|pc| pc.confirm_negotiation_needed())))?;
            if needed { simple(cx, "negotiationneeded") } else { Ok(()) }
        }
        RtcEvent::SignalingStateChange(_) => simple(cx, "signalingstatechange"),
        RtcEvent::IceGatheringStateChange(s) => {
            told(cx, &|states| states.gathering = s)?;
            fire_at(cx, tid, Layer::Ice, "gatheringstatechange")?;
            simple(cx, "icegatheringstatechange")
        }
        RtcEvent::IceConnectionStateChange(s) => {
            told(cx, &|states| states.ice = s)?;
            fire_at(cx, tid, Layer::Ice, "statechange")?;
            simple(cx, "iceconnectionstatechange")
        }
        RtcEvent::ConnectionStateChange(s) => {
            told(cx, &|states| states.connection = s)?;
            simple(cx, "connectionstatechange")
        }
        RtcEvent::DtlsStateChange(s) => {
            told(cx, &|states| states.dtls = s)?;
            fire_at(cx, tid, Layer::Dtls, "statechange")
        }
        RtcEvent::DtlsError(failure) => fire_dtls_error(cx, tid, failure),
        RtcEvent::SctpStateChange(s) => {
            told(cx, &|states| states.sctp = s)?;
            fire_at(cx, tid, Layer::Sctp, "statechange")
        }
        RtcEvent::SelectedCandidatePairChange => fire_at(cx, tid, Layer::Ice, "selectedcandidatepairchange"),
        RtcEvent::IceCandidate(c) => {
            let fields = with_host(cx, |vm, h| {
                let Some(c) = c else { return Ok([("candidate", JsValue::NULL), ("url", JsValue::NULL)]) };
                let known = pc_ref(h, tid).and_then(|pc| pc.local_ice_candidates().into_iter().find(|k| k.init.candidate == c.candidate));
                let info = match known { Some(k) => CandidateInfo { init: c, fields: k.fields }, None => CandidateInfo::new(c) };
                let candidate = candidate_info_obj(vm, h, &info);
                Ok([("candidate", candidate), ("url", internal(vm, candidate, CANDIDATE.len() - 1))])
            })?;
            fire(cx, obj, "icecandidate", "RTCPeerConnectionIceEvent", &fields)
        }
        RtcEvent::IceCandidateError { address, port, url, error_code, error_text } => {
            let port = if address.is_some() { JsValue::from_i32(port.into()) } else { JsValue::NULL };
            let address = address.map_or(JsValue::NULL, |a| cx.vm.new_string(&a));
            let (url, reason) = (cx.vm.new_string(&url), cx.vm.new_string(&error_text));
            let fields = [("address", address), ("port", port), ("url", url), ("errorCode", JsValue::from_i32(error_code.into())), ("errorText", reason)];
            fire(cx, obj, "icecandidateerror", "RTCPeerConnectionIceErrorEvent", &fields)
        }
        RtcEvent::TrackRemoved { track_id, stream_ids, .. } => {
            let told = with_host(cx, |vm, h| Ok(leave_streams(vm, h, tid, track_id, &stream_ids)))?;
            fire_at_streams(cx, "removetrack", told)
        }
        RtcEvent::Track { transceiver_id, track_id, stream_ids, .. } => {
            let told = with_host(cx, |vm, h| {
                let mut told = join_streams(vm, h, tid, track_id, &stream_ids);
                // All tracks of a description are in their streams before script hears of one.
                let more: Vec<_> = h.sub.rtc.notes.iter().map_while(|n| match n {
                    RtcNote::Peer(id, RtcEvent::Track { track_id, stream_ids, .. }) if *id == tid => Some((*track_id, stream_ids.clone())),
                    _ => None,
                }).collect();
                for (track, stream_ids) in more { told.extend(join_streams(vm, h, tid, track, &stream_ids)); }
                Ok(told)
            })?;
            fire_at_streams(cx, "addtrack", told)?;
            match with_host(cx, |vm, h| Ok(track_fields(vm, h, tid, transceiver_id, &stream_ids)))? {
                Some(fields) => fire(cx, obj, "track", "RTCTrackEvent", &fields),
                None => Ok(()),
            }
        }
        RtcEvent::OperationDone { id, result } => {
            let cap = with_host(cx, |_, h| Ok(h.sub.rtc.peers.get_mut(&tid).and_then(|p| p.operations.remove(&id))))?;
            let Some(cap) = cap else { return Ok(()) };
            cx.with_temp_roots(|cx| {
                cap.root(cx);
                let value = match result {
                    Ok(OperationResult::Description(d)) => { let v = desc_init(cx.vm, &d); Ok(cx.root(v)) }
                    Ok(OperationResult::Done) => Ok(JsValue::UNDEFINED),
                    Err(e) => Err(with_host(cx, |vm, h| Ok(rtc_err(vm, h, e)))?),
                };
                cap.settle(cx, value).map(|_| ())
            })
        }
        ev => crate::rtc_dc_js::deliver(cx, tid, obj, ev),
    }
}

/// Installs the `RTC*` interfaces when WebRTC is enabled for this runtime.
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let c = &h.config.rtc_config;
    if !c.enable_webrtc || c.webrtc_policy == WebRtcPolicy::Disabled { return; }
    crate::rtc_events_js::install(vm, h);
    install_desc_cand(vm, h);
    install_stats(vm, h);
    crate::rtc_rtp_js::install(vm, h);
    crate::rtc_transport_js::install(vm, h);
    crate::rtc_dc_js::install(vm, h);
    install_pc(vm, h);
}
