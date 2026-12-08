//! `RTCPeerConnection`, `RTCSessionDescription`, `RTCIceCandidate`, `RTCRtpTransceiver`,
//! `RTCRtpSender`, `RTCRtpReceiver`, `RTCStatsReport` and the `RTCPeerConnectionIceEvent` /
//! `RTCTrackEvent` interfaces, over `makepad_web_rtc::RtcPeerConnection`.
//!
//! Installed only when `RuntimeConfig::rtc_config` enables WebRTC (otherwise
//! `typeof RTCPeerConnection === "undefined"`). Under `WebRtcPolicy::PromptPerOrigin` the
//! constructor throws `NotAllowedError` until the origin holds a camera or microphone grant.
//!
//! Every JSEP operation (`createOffer`, `setLocalDescription`, `addIceCandidate`, `getStats`, ...)
//! runs on the engine at once and settles its promise on the next turn. Transceiver, sender and
//! receiver wrappers are cached in the connection wrapper's `extra` object, so they keep their
//! identity for as long as the connection is reachable.

use crate::events_js::idl;
use crate::js_host::{accessor, arg, field, internal, method, own, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal, new_proto};
use crate::rtc_js::{
    engine, err_pair, extra, fire, mirror_cached_grants, new_plain, new_target, origin, promise_note, rtc_err, target, Owner, PeerRec,
    RtcClasses, RtcNote,
};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, HostClassId, JsContext, JsValue, NativeCallback, ObjectKind, PropFlags};
use makepad_web_rtc::{
    BundlePolicy, DataChannelState, DtlsTransportState, IceCandidateInit, IceServerConfig, IceTransportPolicy,
    PeerConnectionState, RtcConfiguration, RtcEvent, RtcPeerConnection, RtcStatEntry, RtpTransceiver, SdpType,
    SessionDescription, SignalingState, TrackKind, TransceiverDirection,
};
use makepad_web_types::rtc::WebRtcPolicy;
use std::collections::HashMap;

type Fail = (&'static str, String);

fn closed() -> Fail { ("InvalidStateError", "The RTCPeerConnection is closed".into()) }

fn peer_this(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| target(vm, h, t, |r, id| r.peers.contains_key(&id)).ok_or_else(|| vm.type_error("Illegal invocation")))
}

/// The engine connection behind wrapper `tid`, while it is open.
fn live_pc(h: &mut WebHost, tid: u64) -> Result<&mut RtcPeerConnection, Fail> {
    let rec = h.sub.rtc.peers.get(&tid).filter(|p| !p.closed).ok_or_else(closed)?;
    let pc = rec.pc;
    h.sub.rtc.engine.as_mut().and_then(|e| e.peer_mut(pc)).ok_or_else(closed)
}

fn pc_ref(h: &WebHost, tid: u64) -> Option<&RtcPeerConnection> {
    let pc = h.sub.rtc.peers.get(&tid).filter(|p| !p.closed)?.pc;
    h.sub.rtc.engine.as_ref()?.peer(pc)
}

fn str_arg(cx: &mut JsContext, o: JsValue, key: &str) -> JsResult<Option<String>> {
    let v = cx.get_named(o, key)?;
    if v.is_nullish() { Ok(None) } else { Ok(Some(cx.to_string(v)?.to_string())) }
}

fn string_list(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<String>> {
    if v.is_nullish() { return Ok(Vec::new()); }
    if !v.is_object() { return Ok(vec![cx.to_string(v)?.to_string()]); }
    let n = cx.get_named(v, "length")?;
    let mut out = Vec::new();
    for i in 0..cx.to_uint32(n)?.min(64) as usize {
        let item = cx.get_index(v, i)?;
        out.push(cx.to_string(item)?.to_string());
    }
    Ok(out)
}

fn parse_config(cx: &mut JsContext, c: JsValue) -> JsResult<RtcConfiguration> {
    let mut cfg = RtcConfiguration::default();
    if !c.is_object() { return Ok(cfg); }
    let servers = cx.get_named(c, "iceServers")?;
    if servers.is_object() {
        let n = cx.get_named(servers, "length")?;
        for i in 0..cx.to_uint32(n)?.min(64) as usize {
            let s = cx.get_index(servers, i)?;
            if !s.is_object() { return Err(cx.vm.type_error("an iceServers entry must be an object")); }
            let mut urls = cx.get_named(s, "urls")?;
            if urls.is_undefined() { urls = cx.get_named(s, "url")?; }
            let urls = string_list(cx, urls)?;
            cfg.ice_servers.push(IceServerConfig { urls, username: str_arg(cx, s, "username")?, credential: str_arg(cx, s, "credential")? });
        }
    }
    if str_arg(cx, c, "iceTransportPolicy")?.as_deref() == Some("relay") { cfg.ice_transport_policy = IceTransportPolicy::Relay; }
    cfg.bundle_policy = match str_arg(cx, c, "bundlePolicy")?.as_deref() {
        Some("max-compat") => BundlePolicy::MaxCompat, Some("max-bundle") => BundlePolicy::MaxBundle, _ => BundlePolicy::Balanced,
    };
    let pool = cx.get_named(c, "iceCandidatePoolSize")?;
    if !pool.is_undefined() { cfg.ice_candidate_pool_size = cx.to_number(pool)?.clamp(0.0, 255.0) as u8; }
    Ok(cfg)
}

fn pc_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "RTCPeerConnection")?;
    let cfg = parse_config(cx, arg(a, 0))?;
    with_host(cx, |vm, h| {
        let o = origin(h);
        // A camera / microphone grant the browser remembers ("Always allow") counts from the first
        // connection after a reload, and lifts the ICE privacy filter like a fresh one.
        if h.config.rtc_config.webrtc_policy == WebRtcPolicy::PromptPerOrigin { mirror_cached_grants(h); }
        if h.config.rtc_config.webrtc_policy == WebRtcPolicy::PromptPerOrigin && !engine(h).privacy().has_any_grant(&o) {
            return Err(h.dom_exception(vm, "NotAllowedError", "WebRTC is not enabled for this origin"));
        }
        let pc = match engine(h).create_peer_connection(cfg) { Ok(pc) => pc, Err(e) => return Err(rtc_err(vm, h, e)) };
        let cache = vm.new_object();
        let (tid, obj) = new_target(vm, h, proto, Owner::Peer, JsValue::from_obj(cache));
        h.sub.rtc.peers.insert(tid, PeerRec { obj, pc, closed: false, channels: HashMap::new(), remote_streams: HashMap::new() });
        Ok(JsValue::from_obj(obj))
    })
}

// ----- Descriptions and candidates -----

fn sdp_type(s: &str) -> Option<SdpType> {
    Some(match s { "offer" => SdpType::Offer, "answer" => SdpType::Answer, "pranswer" => SdpType::Pranswer, "rollback" => SdpType::Rollback, _ => return None })
}

/// An `RTCSessionDescriptionInit` dictionary (what `createOffer` / `createAnswer` resolve with).
fn desc_init(vm: &mut Vm, d: &SessionDescription) -> JsValue {
    let o = vm.new_object();
    let (t, s) = (vm.new_string(d.sdp_type.as_str()), vm.new_string(&d.sdp));
    field(vm, o, "type", t);
    field(vm, o, "sdp", s);
    JsValue::from_obj(o)
}

fn desc_obj(vm: &mut Vm, h: &mut WebHost, d: Option<&SessionDescription>) -> JsValue {
    let Some(d) = d else { return JsValue::NULL };
    let slots = vec![vm.new_string(d.sdp_type.as_str()), vm.new_string(&d.sdp)];
    new_plain(vm, h, "RTCSessionDescription", |c| c.desc, 0, slots)
}

pub(crate) fn candidate_obj(vm: &mut Vm, h: &mut WebHost, c: &IceCandidateInit) -> JsValue {
    let mid = c.sdp_mid.as_deref().map_or(JsValue::NULL, |m| vm.new_string(m));
    let line = c.sdp_mline_index.map_or(JsValue::NULL, |i| JsValue::number(f64::from(i)));
    let ufrag = c.username_fragment.as_deref().map_or(JsValue::NULL, |u| vm.new_string(u));
    let slots = vec![vm.new_string(&c.candidate), mid, line, ufrag];
    new_plain(vm, h, "RTCIceCandidate", |c| c.cand, 0, slots)
}

fn slot_of(cx: &mut JsContext, t: JsValue, class: fn(RtcClasses) -> HostClassId, i: usize) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let c = class(h.sub.rtc.classes.expect("rtc installed"));
        if dyn_id(vm, t, c).is_none() { return Err(vm.type_error("Illegal invocation")); }
        Ok(internal(vm, t, i))
    })
}

fn to_json(cx: &mut JsContext, t: JsValue, class: fn(RtcClasses) -> HostClassId, names: &[&str]) -> JsResult<JsValue> {
    let mut vals = Vec::new();
    for i in 0..names.len() { vals.push(slot_of(cx, t, class, i)?); }
    let o = cx.vm.new_object();
    for (k, v) in names.iter().zip(vals) { field(cx.vm, o, k, v); }
    Ok(JsValue::from_obj(o))
}

/// A space-separated field of an `RTCIceCandidate`'s `candidate:` line.
fn cand_part(cx: &mut JsContext, t: JsValue, part: usize) -> JsResult<JsValue> {
    let line = slot_of(cx, t, |c| c.cand, 0)?;
    let s = cx.to_string(line)?.to_string();
    let words: Vec<&str> = s.trim_start_matches("a=").trim_start_matches("candidate:").split_whitespace().collect();
    let w = match part {
        6 => words.iter().position(|&w| w == "typ").and_then(|i| words.get(i + 1)).copied(),
        _ => words.get(part).copied(),
    };
    Ok(match (w, part) {
        (None, _) => JsValue::NULL,
        (Some(w), 1 | 3 | 5) => w.parse::<f64>().map_or(JsValue::NULL, JsValue::number),
        (Some("1"), 7) => cx.vm.new_string("rtp"),
        (Some(_), 7) => cx.vm.new_string("rtcp"),
        (Some(w), 2) => cx.vm.new_string(&w.to_ascii_lowercase()),
        (Some(w), _) => cx.vm.new_string(w),
    })
}

fn install_desc_cand(vm: &mut Vm, h: &mut WebHost) {
    let d = define_interface(vm, h, "RTCSessionDescription", "", |cx, _, a| {
        new_proto(cx, "RTCSessionDescription")?;
        let init = arg(a, 0);
        let (ty, sdp) = if init.is_object() { (str_arg(cx, init, "type")?, str_arg(cx, init, "sdp")?) } else { (None, None) };
        let Some(ty) = ty.and_then(|t| sdp_type(&t)) else { return Err(cx.vm.type_error("RTCSessionDescription needs a valid type")) };
        with_host(cx, |vm, h| Ok(desc_obj(vm, h, Some(&SessionDescription { sdp_type: ty, sdp: sdp.unwrap_or_default() }))))
    });
    accessor(vm, d, "type", Some(|cx, t, _| slot_of(cx, t, |c| c.desc, 0)), None);
    accessor(vm, d, "sdp", Some(|cx, t, _| slot_of(cx, t, |c| c.desc, 1)), None);
    method(vm, d, "toJSON", 0, |cx, t, _| to_json(cx, t, |c| c.desc, &["type", "sdp"]));

    let c = define_interface(vm, h, "RTCIceCandidate", "", |cx, _, a| {
        new_proto(cx, "RTCIceCandidate")?;
        let init = parse_candidate(cx, arg(a, 0))?;
        if init.sdp_mid.is_none() && init.sdp_mline_index.is_none() {
            return Err(cx.vm.type_error("RTCIceCandidate needs sdpMid or sdpMLineIndex"));
        }
        with_host(cx, |vm, h| Ok(candidate_obj(vm, h, &init)))
    });
    accessor(vm, c, "candidate", Some(|cx, t, _| slot_of(cx, t, |c| c.cand, 0)), None);
    accessor(vm, c, "sdpMid", Some(|cx, t, _| slot_of(cx, t, |c| c.cand, 1)), None);
    accessor(vm, c, "sdpMLineIndex", Some(|cx, t, _| slot_of(cx, t, |c| c.cand, 2)), None);
    accessor(vm, c, "usernameFragment", Some(|cx, t, _| slot_of(cx, t, |c| c.cand, 3)), None);
    accessor(vm, c, "foundation", Some(|cx, t, _| cand_part(cx, t, 0)), None);
    accessor(vm, c, "component", Some(|cx, t, _| cand_part(cx, t, 7)), None);
    accessor(vm, c, "protocol", Some(|cx, t, _| cand_part(cx, t, 2)), None);
    accessor(vm, c, "priority", Some(|cx, t, _| cand_part(cx, t, 3)), None);
    accessor(vm, c, "address", Some(|cx, t, _| cand_part(cx, t, 4)), None);
    accessor(vm, c, "port", Some(|cx, t, _| cand_part(cx, t, 5)), None);
    accessor(vm, c, "type", Some(|cx, t, _| cand_part(cx, t, 6)), None);
    method(vm, c, "toJSON", 0, |cx, t, _| to_json(cx, t, |c| c.cand, &["candidate", "sdpMid", "sdpMLineIndex", "usernameFragment"]));
}

/// An `RTCIceCandidateInit` (or `RTCIceCandidate`); `null`/`undefined` is the end of candidates.
fn parse_candidate(cx: &mut JsContext, c: JsValue) -> JsResult<IceCandidateInit> {
    let mut init = IceCandidateInit { candidate: String::new(), sdp_mid: None, sdp_mline_index: None, username_fragment: None };
    if c.is_nullish() { return Ok(init); }
    if !c.is_object() { return Err(cx.vm.type_error("not an RTCIceCandidateInit")); }
    init.candidate = str_arg(cx, c, "candidate")?.unwrap_or_default();
    init.sdp_mid = str_arg(cx, c, "sdpMid")?;
    let line = cx.get_named(c, "sdpMLineIndex")?;
    if !line.is_nullish() { init.sdp_mline_index = Some(cx.to_number(line)?.clamp(0.0, 65_535.0) as u16); }
    init.username_fragment = str_arg(cx, c, "usernameFragment")?;
    Ok(init)
}

// ----- JSEP operations -----

fn sdp_op(cx: &mut JsContext, t: JsValue, answer: bool) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    promise_note(cx, move |vm, h| {
        let pc = live_pc(h, tid)?;
        let d = if answer { pc.create_answer() } else { pc.create_offer() }.map_err(err_pair)?;
        Ok(desc_init(vm, &d))
    })
}

fn set_desc(cx: &mut JsContext, t: JsValue, a: &[JsValue], local: bool) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    let d = arg(a, 0);
    let (ty, sdp) = if d.is_object() { (str_arg(cx, d, "type")?, str_arg(cx, d, "sdp")?.unwrap_or_default()) } else { (None, String::new()) };
    promise_note(cx, move |_, h| {
        let pc = live_pc(h, tid)?;
        let kind = match ty.as_deref() {
            None => None,
            Some(t) => Some(sdp_type(t).ok_or(("TypeError", format!("'{t}' is not a valid RTCSdpType")))?),
        };
        let desc = match kind {
            Some(SdpType::Rollback) => SessionDescription { sdp_type: SdpType::Rollback, sdp: String::new() },
            Some(k) if !sdp.is_empty() => SessionDescription { sdp_type: k, sdp },
            // An implicit description: what `createOffer` / `createAnswer` would give now.
            Some(SdpType::Offer) if local => pc.create_offer().map_err(err_pair)?,
            Some(SdpType::Answer | SdpType::Pranswer) if local => pc.create_answer().map_err(err_pair)?,
            None if local && pc.signaling_state() == SignalingState::HaveRemoteOffer => pc.create_answer().map_err(err_pair)?,
            None if local => pc.create_offer().map_err(err_pair)?,
            _ => return Err(("TypeError", "setRemoteDescription needs a type and an sdp".into())),
        };
        if local { pc.set_local_description(desc) } else { pc.set_remote_description(desc) }.map_err(err_pair)?;
        Ok(JsValue::UNDEFINED)
    })
}

fn add_ice(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    let init = parse_candidate(cx, arg(a, 0))?;
    if !init.candidate.is_empty() && init.sdp_mid.is_none() && init.sdp_mline_index.is_none() {
        return Err(cx.vm.type_error("a candidate needs sdpMid or sdpMLineIndex"));
    }
    promise_note(cx, move |_, h| {
        live_pc(h, tid)?.add_ice_candidate(init).map_err(err_pair)?;
        Ok(JsValue::UNDEFINED)
    })
}

fn close_pc(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    with_host(cx, |_, h| {
        let r = &mut h.sub.rtc;
        let Some(p) = r.peers.get_mut(&tid).filter(|p| !p.closed) else { return Ok(JsValue::UNDEFINED) };
        p.closed = true;
        let (pc, chans): (u64, Vec<u64>) = (p.pc, p.channels.values().copied().collect());
        // `close()` ends its receivers and channels without firing events.
        let mut remote = Vec::new();
        if let Some(c) = r.engine.as_mut().and_then(|e| e.peer_mut(pc)) {
            remote = c.transceivers().iter().map(|x| x.receiver.track.id()).collect();
            c.close();
        }
        for id in remote.iter().filter_map(|t| r.track_ids.get(t)) {
            if let Some(t) = r.tracks.get_mut(id) { t.ended_seen = true; }
        }
        for c in chans { if let Some(c) = r.channels.get_mut(&c) { c.state = DataChannelState::Closed; } }
        r.notes.retain(|n| !matches!(n, RtcNote::Peer(id, _) if *id == tid));
        Ok(JsValue::UNDEFINED)
    })
}

// ----- Stats -----

fn dtls_of(s: PeerConnectionState) -> DtlsTransportState {
    match s {
        PeerConnectionState::Connected => DtlsTransportState::Connected,
        PeerConnectionState::Connecting => DtlsTransportState::Connecting,
        PeerConnectionState::Failed => DtlsTransportState::Failed,
        PeerConnectionState::Closed => DtlsTransportState::Closed,
        _ => DtlsTransportState::New,
    }
}

fn stat_obj(vm: &mut Vm, e: &RtcStatEntry, ts: f64) -> JsValue {
    let o = vm.new_object();
    let s = |vm: &mut Vm, k: &str, v: &str| { let v = vm.new_string(v); field(vm, o, k, v); };
    let n = |vm: &mut Vm, k: &str, v: f64| field(vm, o, k, JsValue::number(v));
    let (id, ty) = match e {
        RtcStatEntry::InboundRtp { id, .. } => (id, "inbound-rtp"),
        RtcStatEntry::OutboundRtp { id, .. } => (id, "outbound-rtp"),
        RtcStatEntry::CandidatePair { id, .. } => (id, "candidate-pair"),
        RtcStatEntry::Transport { id, .. } => (id, "transport"),
        RtcStatEntry::DataChannel { id, .. } => (id, "data-channel"),
    };
    s(vm, "id", id);
    s(vm, "type", ty);
    n(vm, "timestamp", ts);
    match e {
        RtcStatEntry::InboundRtp { kind, ssrc, packets_received, packets_lost, bytes_received, frames_decoded, keyframes_decoded, jitter, .. } => {
            s(vm, "kind", kind.as_str());
            for (k, v) in [("ssrc", f64::from(*ssrc)), ("packetsReceived", *packets_received as f64), ("packetsLost", *packets_lost as f64),
                ("bytesReceived", *bytes_received as f64), ("jitter", *jitter)] { n(vm, k, v); }
            if *kind == TrackKind::Video {
                n(vm, "framesDecoded", *frames_decoded as f64);
                n(vm, "keyFramesDecoded", *keyframes_decoded as f64);
            }
        }
        RtcStatEntry::OutboundRtp { kind, ssrc, packets_sent, bytes_sent, frames_encoded, keyframes_encoded, .. } => {
            s(vm, "kind", kind.as_str());
            for (k, v) in [("ssrc", f64::from(*ssrc)), ("packetsSent", *packets_sent as f64), ("bytesSent", *bytes_sent as f64)] { n(vm, k, v); }
            if *kind == TrackKind::Video {
                n(vm, "framesEncoded", *frames_encoded as f64);
                n(vm, "keyFramesEncoded", *keyframes_encoded as f64);
            }
        }
        RtcStatEntry::CandidatePair { state, nominated, bytes_sent, bytes_received, current_round_trip_time, available_outgoing_bitrate, .. } => {
            s(vm, "state", state);
            field(vm, o, "nominated", JsValue::from_bool(*nominated));
            n(vm, "bytesSent", *bytes_sent as f64);
            n(vm, "bytesReceived", *bytes_received as f64);
            if let Some(r) = current_round_trip_time { n(vm, "currentRoundTripTime", *r); }
            if let Some(b) = available_outgoing_bitrate { n(vm, "availableOutgoingBitrate", *b as f64); }
        }
        RtcStatEntry::Transport { dtls_state, bytes_sent, bytes_received, .. } => {
            s(vm, "dtlsState", dtls_state.as_str());
            n(vm, "bytesSent", *bytes_sent as f64);
            n(vm, "bytesReceived", *bytes_received as f64);
        }
        RtcStatEntry::DataChannel { label, state, messages_sent, bytes_sent, messages_received, bytes_received, .. } => {
            s(vm, "label", label);
            s(vm, "state", state.as_str());
            for (k, v) in [("messagesSent", *messages_sent), ("bytesSent", *bytes_sent), ("messagesReceived", *messages_received), ("bytesReceived", *bytes_received)] {
                n(vm, k, v as f64);
            }
        }
    }
    JsValue::from_obj(o)
}

/// An `RTCStatsReport` for connection `tid`. Before the transport's first stats tick (every
/// 50 ms) the report would be empty, so it then carries the transport and data channels as they are.
fn stats_report(vm: &mut Vm, h: &mut WebHost, tid: u64) -> Result<JsValue, Fail> {
    let now = h.clock.now();
    let (report, state) = match pc_ref(h, tid) {
        Some(p) => (p.get_stats(), p.connection_state()),
        None => (Default::default(), PeerConnectionState::Closed),
    };
    let mut entries = report.entries;
    if entries.is_empty() {
        entries.push(RtcStatEntry::Transport { id: "T01".into(), dtls_state: dtls_of(state), bytes_sent: 0, bytes_received: 0 });
        let mut chans: Vec<u64> = h.sub.rtc.peers.get(&tid).map(|p| p.channels.values().copied().collect()).unwrap_or_default();
        chans.sort_unstable();
        for c in chans.iter().filter_map(|c| h.sub.rtc.channels.get(c)) {
            entries.push(RtcStatEntry::DataChannel {
                id: format!("D{}", c.dc.0), label: c.label.clone(), state: c.state,
                messages_sent: 0, bytes_sent: 0, messages_received: 0, bytes_received: 0,
            });
        }
    }
    let items: Vec<JsValue> = entries.iter().map(|e| stat_obj(vm, e, now)).collect();
    Ok(new_plain(vm, h, "RTCStatsReport", |c| c.stats, tid, items))
}

/// The report's entries as `(id, stats object)`.
fn report_items(cx: &mut JsContext, t: JsValue) -> JsResult<Vec<(String, JsValue)>> {
    let items = with_host(cx, |vm, h| {
        let c = h.sub.rtc.classes.expect("rtc installed").stats;
        if dyn_id(vm, t, c).is_none() { return Err(vm.type_error("Illegal invocation")); }
        Ok(match &vm.heap.obj(t.as_obj().expect("checked")).kind { ObjectKind::Host { internal, .. } => internal.clone(), _ => Vec::new() })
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
    let mark = cx.root_mark();
    cx.root(arr);
    let f = cx.get_named(arr, "values")?;
    let r = cx.call(f, arr, &[]);
    cx.root_reset(mark);
    r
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
    let entries: NativeCallback = |cx, t, _| report_iter(cx, t, 2);
    let f = vm.new_native_fn("entries", 0, entries, false);
    vm.define_value(r, Atom::SYM_ITERATOR, JsValue::from_obj(f), PropFlags::HIDDEN);
}

// ----- Transceivers, senders and receivers -----

#[derive(Clone, Copy, PartialEq)]
enum Part { Transceiver, Sender, Receiver }

impl Part {
    fn key(self) -> char { match self { Part::Transceiver => 'x', Part::Sender => 's', Part::Receiver => 'r' } }
    fn proto(self) -> &'static str { match self { Part::Transceiver => "RTCRtpTransceiver", Part::Sender => "RTCRtpSender", Part::Receiver => "RTCRtpReceiver" } }
    fn class(self, c: RtcClasses) -> HostClassId { match self { Part::Transceiver => c.transceiver, Part::Sender => c.sender, Part::Receiver => c.receiver } }
}

/// The cached wrapper of connection `tid`'s transceiver, sender or receiver `id`.
fn part_obj(vm: &mut Vm, h: &mut WebHost, tid: u64, part: Part, id: u64) -> JsValue {
    let pc_obj = h.sub.rtc.peers[&tid].obj;
    let cache = extra(vm, pc_obj).as_obj().expect("peer cache");
    let key = format!("{}{id}", part.key());
    let cached = own(vm, cache, &key);
    if cached.is_object() { return cached; }
    let v = new_plain(vm, h, part.proto(), |c| part.class(c), id, vec![JsValue::from_obj(pc_obj)]);
    field(vm, cache, &key, v);
    v
}

/// `(connection wrapper id, part id)` of a transceiver, sender or receiver wrapper.
fn part_this(vm: &Vm, h: &WebHost, t: JsValue, part: Part) -> JsResult<(u64, u64)> {
    let c = part.class(h.sub.rtc.classes.expect("rtc installed"));
    let id = dyn_id(vm, t, c).ok_or_else(|| makepad_js::error::JsException::Thrown(JsValue::UNDEFINED))?;
    let pc = h.try_id(vm, internal(vm, t, 0), HostClass::EventTargetObj).filter(|p| h.sub.rtc.peers.contains_key(p));
    pc.map(|p| (p, id)).ok_or(makepad_js::error::JsException::Thrown(JsValue::UNDEFINED))
}

fn with_part<R>(cx: &mut JsContext, t: JsValue, part: Part, f: impl FnOnce(&mut Vm, &mut WebHost, u64, Option<RtpTransceiver>) -> JsResult<R>) -> JsResult<R> {
    with_host(cx, |vm, h| {
        let Ok((tid, id)) = part_this(vm, h, t, part) else { return Err(vm.type_error("Illegal invocation")) };
        let tr = h.sub.rtc.peers.get(&tid).and_then(|p| h.sub.rtc.engine.as_ref()?.peer(p.pc)).and_then(|pc| {
            pc.transceivers().iter().find(|x| match part {
                Part::Transceiver => x.id == id, Part::Sender => x.sender.id == id, Part::Receiver => x.receiver.id == id,
            }).cloned()
        });
        f(vm, h, tid, tr)
    })
}

fn direction(value: &str) -> Option<TransceiverDirection> {
    Some(match value {
        "sendrecv" => TransceiverDirection::SendRecv, "sendonly" => TransceiverDirection::SendOnly,
        "recvonly" => TransceiverDirection::RecvOnly, "inactive" => TransceiverDirection::Inactive,
        _ => return None,
    })
}

fn set_direction(cx: &mut JsContext, t: JsValue, dir: TransceiverDirection) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let (tid, id) = part_this(vm, h, t, Part::Transceiver).map_err(|_| vm.type_error("Illegal invocation"))?;
        live_pc(h, tid).and_then(|pc| pc.set_transceiver_direction(id, dir).map_err(err_pair))
            .map(|_| JsValue::UNDEFINED).map_err(|(name, msg)| h.dom_exception(vm, name, &msg))
    })
}

fn dir_str(d: TransceiverDirection) -> &'static str {
    match d {
        TransceiverDirection::SendRecv => "sendrecv", TransceiverDirection::SendOnly => "sendonly",
        TransceiverDirection::RecvOnly => "recvonly", TransceiverDirection::Inactive => "inactive",
        TransceiverDirection::Stopped => "stopped",
    }
}

fn part_track(vm: &mut Vm, h: &mut WebHost, tr: Option<RtpTransceiver>, sender: bool) -> JsValue {
    let Some(tr) = tr else { return JsValue::NULL };
    let track = if sender { tr.sender.track } else { Some(tr.receiver.track) };
    track.map_or(JsValue::NULL, |t| JsValue::from_obj(crate::media_devices_js::wrap_track(vm, h, t, sender).1))
}

fn parameters(cx: &mut JsContext) -> JsValue {
    let o = cx.vm.new_object();
    let enc = cx.vm.new_object();
    field(cx.vm, enc, "active", JsValue::TRUE);
    let (encs, empty1, empty2, rtcp) = (cx.vm.new_array(vec![JsValue::from_obj(enc)]), cx.vm.new_array(vec![]), cx.vm.new_array(vec![]), cx.vm.new_object());
    field(cx.vm, rtcp, "reducedSize", JsValue::TRUE);
    let tx = cx.vm.new_string("");
    for (k, v) in [("transactionId", tx), ("encodings", JsValue::from_obj(encs)), ("codecs", JsValue::from_obj(empty1)),
        ("headerExtensions", JsValue::from_obj(empty2)), ("rtcp", JsValue::from_obj(rtcp))] { field(cx.vm, o, k, v); }
    JsValue::from_obj(o)
}

fn install_parts(vm: &mut Vm, h: &mut WebHost) {
    let x = define_interface(vm, h, "RTCRtpTransceiver", "", illegal);
    accessor(vm, x, "mid", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |vm, _, _, tr| {
        Ok(tr.and_then(|t| t.mid).map_or(JsValue::NULL, |m| vm.new_string(&m)))
    })), None);
    accessor(vm, x, "direction", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |vm, _, _, tr| {
        Ok(vm.new_string(tr.map_or("stopped", |t| dir_str(t.direction))))
    })), Some(|cx, t, a| {
        let dir = direction(&cx.to_string(arg(a, 0))?).ok_or_else(|| cx.vm.type_error("invalid RTCRtpTransceiverDirection"))?;
        set_direction(cx, t, dir)
    }));
    accessor(vm, x, "currentDirection", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |vm, _, _, tr| {
        Ok(tr.and_then(|t| t.current_direction).map_or(JsValue::NULL, |d| vm.new_string(dir_str(d))))
    })), None);
    accessor(vm, x, "stopped", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |_, _, _, tr| Ok(JsValue::from_bool(tr.is_none_or(|t| t.stopped))))), None);
    accessor(vm, x, "sender", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |vm, h, tid, tr| {
        Ok(tr.map_or(JsValue::NULL, |t| part_obj(vm, h, tid, Part::Sender, t.sender.id)))
    })), None);
    accessor(vm, x, "receiver", Some(|cx, t, _| with_part(cx, t, Part::Transceiver, |vm, h, tid, tr| {
        Ok(tr.map_or(JsValue::NULL, |t| part_obj(vm, h, tid, Part::Receiver, t.receiver.id)))
    })), None);
    method(vm, x, "stop", 0, |cx, t, _| set_direction(cx, t, TransceiverDirection::Stopped));
    method(vm, x, "setCodecPreferences", 1, |cx, t, _| with_part(cx, t, Part::Transceiver, |_, _, _, _| Ok(JsValue::UNDEFINED)));

    let s = define_interface(vm, h, "RTCRtpSender", "", illegal);
    accessor(vm, s, "track", Some(|cx, t, _| with_part(cx, t, Part::Sender, |vm, h, _, tr| Ok(part_track(vm, h, tr, true)))), None);
    accessor(vm, s, "transport", Some(|_, _, _| Ok(JsValue::NULL)), None);
    accessor(vm, s, "dtmf", Some(|_, _, _| Ok(JsValue::NULL)), None);
    method(vm, s, "getParameters", 0, |cx, t, _| { with_part(cx, t, Part::Sender, |_, _, _, _| Ok(()))?; Ok(parameters(cx)) });
    method(vm, s, "setParameters", 1, |cx, t, _| {
        with_part(cx, t, Part::Sender, |_, _, _, _| Ok(()))?;
        promise_note(cx, |_, _| Ok(JsValue::UNDEFINED))
    });
    method(vm, s, "replaceTrack", 1, |cx, t, a| {
        let (tid, sender) = with_host(cx, |vm, h| {
            part_this(vm, h, t, Part::Sender).map_err(|_| vm.type_error("Illegal invocation"))
        })?;
        let next = arg(a, 0);
        promise_note(cx, |vm, h| {
            let track = if next.is_null() { None } else {
                let id = target(vm, h, next, |r, id| r.tracks.contains_key(&id))
                    .ok_or_else(|| ("TypeError", "replaceTrack needs a MediaStreamTrack or null".into()))?;
                Some(h.sub.rtc.tracks[&id].track.clone())
            };
            let pc = live_pc(h, tid)?;
            if let Some(track) = &track { pc.register_track(track); }
            pc.replace_track(sender, track.map(|t| t.id())).map_err(err_pair)?;
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, s, "getStats", 0, |cx, t, _| {
        let tid = with_part(cx, t, Part::Sender, |_, _, tid, _| Ok(tid))?;
        promise_note(cx, move |vm, h| stats_report(vm, h, tid))
    });

    let r = define_interface(vm, h, "RTCRtpReceiver", "", illegal);
    accessor(vm, r, "track", Some(|cx, t, _| with_part(cx, t, Part::Receiver, |vm, h, _, tr| Ok(part_track(vm, h, tr, false)))), None);
    accessor(vm, r, "transport", Some(|_, _, _| Ok(JsValue::NULL)), None);
    method(vm, r, "getParameters", 0, |cx, t, _| { with_part(cx, t, Part::Receiver, |_, _, _, _| Ok(()))?; Ok(parameters(cx)) });
    method(vm, r, "getSynchronizationSources", 0, |cx, _, _| Ok(JsValue::from_obj(cx.vm.new_array(vec![]))));
    method(vm, r, "getContributingSources", 0, |cx, _, _| Ok(JsValue::from_obj(cx.vm.new_array(vec![]))));
    method(vm, r, "getStats", 0, |cx, t, _| {
        let tid = with_part(cx, t, Part::Receiver, |_, _, tid, _| Ok(tid))?;
        promise_note(cx, move |vm, h| stats_report(vm, h, tid))
    });
}

/// `getTransceivers()` (0), `getSenders()` (1) or `getReceivers()` (2).
fn part_list(cx: &mut JsContext, t: JsValue, which: u8) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    with_host(cx, |vm, h| {
        let ids: Vec<(u64, u64, u64)> = pc_ref(h, tid).map(|p| p.transceivers().iter().map(|x| (x.id, x.sender.id, x.receiver.id)).collect()).unwrap_or_default();
        let objs: Vec<JsValue> = ids.into_iter().map(|(x, s, r)| match which {
            0 => part_obj(vm, h, tid, Part::Transceiver, x), 1 => part_obj(vm, h, tid, Part::Sender, s), _ => part_obj(vm, h, tid, Part::Receiver, r),
        }).collect();
        Ok(JsValue::from_obj(vm.new_array(objs)))
    })
}

fn add_track(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    with_host(cx, |vm, h| {
        let Some(track) = crate::rtc_js::target(vm, h, arg(a, 0), |r, id| r.tracks.contains_key(&id)).map(|id| h.sub.rtc.tracks[&id].track.clone()) else {
            return Err(vm.type_error("addTrack needs a MediaStreamTrack"));
        };
        let streams: Vec<String> = a.iter().skip(1).filter_map(|&s| crate::rtc_js::target(vm, h, s, |r, id| r.streams.contains_key(&id)))
            .map(|id| h.sub.rtc.streams[&id].id.clone()).collect();
        let sender = match live_pc(h, tid) {
            Ok(pc) => pc.add_track(track, streams).map_err(err_pair),
            Err(e) => Err(e),
        };
        match sender {
            Ok(id) => Ok(part_obj(vm, h, tid, Part::Sender, id)),
            Err((name, msg)) => Err(h.dom_exception(vm, name, &msg)),
        }
    })
}

fn remove_track(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    with_host(cx, |vm, h| {
        let Ok((owner, id)) = part_this(vm, h, arg(a, 0), Part::Sender) else { return Err(vm.type_error("removeTrack needs an RTCRtpSender")) };
        if owner != tid { return Err(h.dom_exception(vm, "InvalidAccessError", "the sender belongs to another connection")); }
        let r = match live_pc(h, tid) { Ok(pc) => pc.remove_track(id).map_err(err_pair), Err(e) => Err(e) };
        r.map(|_| JsValue::UNDEFINED).map_err(|(n, m)| h.dom_exception(vm, n, &m))
    })
}

fn add_transceiver(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    let init = arg(a, 1);
    let dir = if init.is_object() { str_arg(cx, init, "direction")? } else { None };
    let kind = if arg(a, 0).is_string() { Some(cx.to_string(a[0])?.to_string()) } else { None };
    with_host(cx, |vm, h| {
        let direction = direction(dir.as_deref().unwrap_or("sendrecv"))
            .ok_or_else(|| vm.type_error("invalid RTCRtpTransceiverDirection"))?;
        let res = match kind.as_deref() {
            Some("audio") => live_pc(h, tid).and_then(|pc| pc.add_transceiver(TrackKind::Audio, direction).map_err(err_pair)),
            Some("video") => live_pc(h, tid).and_then(|pc| pc.add_transceiver(TrackKind::Video, direction).map_err(err_pair)),
            Some(_) => return Err(vm.type_error("addTransceiver needs 'audio', 'video' or a MediaStreamTrack")),
            None => {
                let Some(track) = crate::rtc_js::target(vm, h, arg(a, 0), |r, id| r.tracks.contains_key(&id)).map(|id| h.sub.rtc.tracks[&id].track.clone()) else {
                    return Err(vm.type_error("addTransceiver needs 'audio', 'video' or a MediaStreamTrack"));
                };
                live_pc(h, tid).and_then(|pc| {
                    let id = pc.add_transceiver(track.kind(), direction).map_err(err_pair)?;
                    let sender = pc.transceivers().last().expect("new transceiver").sender.id;
                    pc.register_track(&track);
                    pc.replace_track(sender, Some(track.id())).map_err(err_pair)?;
                    Ok(id)
                })
            }
        };
        match res {
            Ok(id) => Ok(part_obj(vm, h, tid, Part::Transceiver, id)),
            Err((n, m)) => Err(h.dom_exception(vm, n, &m)),
        }
    })
}

// ----- RTCPeerConnection -----

/// A state getter: the engine connection's value, or `closed` once it is closed.
fn state_str(cx: &mut JsContext, t: JsValue, f: fn(&RtcPeerConnection) -> &'static str) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    let s = with_host(cx, |_, h| Ok(pc_ref(h, tid).map_or("closed", f)))?;
    Ok(cx.vm.new_string(s))
}

/// `localDescription` (0), `remoteDescription` (1), `current*` (2, 3) or `pending*` (4, 5).
fn desc_get(cx: &mut JsContext, t: JsValue, which: u8) -> JsResult<JsValue> {
    let tid = peer_this(cx, t)?;
    with_host(cx, |vm, h| {
        let Some(pc) = pc_ref(h, tid) else { return Ok(JsValue::NULL) };
        let stable = pc.signaling_state() == SignalingState::Stable;
        let d = if which % 2 == 0 { pc.local_description() } else { pc.remote_description() }.cloned();
        let show = match which / 2 { 0 => true, 1 => stable, _ => !stable };
        Ok(desc_obj(vm, h, d.as_ref().filter(|_| show)))
    })
}

const HANDLERS: [&str; 9] = ["negotiationneeded", "signalingstatechange", "icegatheringstatechange", "iceconnectionstatechange",
    "connectionstatechange", "icecandidate", "icecandidateerror", "track", "datachannel"];

/// `on<kind>` getters and setters for each of `HANDLERS` (non-capturing closures, one per index).
macro_rules! handlers {
    ($vm:expr, $proto:expr, $($i:literal),+) => {$(
        accessor($vm, $proto, &format!("on{}", HANDLERS[$i]), Some(|cx, t, _| idl(cx, t, HANDLERS[$i], None)),
            Some(|cx, t, a| idl(cx, t, HANDLERS[$i], Some(arg(a, 0)))));
    )+};
}

fn install_pc(vm: &mut Vm, h: &mut WebHost) {
    let p = define_interface(vm, h, "RTCPeerConnection", "EventTarget", pc_ctor);
    method(vm, p, "createOffer", 0, |cx, t, _| sdp_op(cx, t, false));
    method(vm, p, "createAnswer", 0, |cx, t, _| sdp_op(cx, t, true));
    method(vm, p, "setLocalDescription", 0, |cx, t, a| set_desc(cx, t, a, true));
    method(vm, p, "setRemoteDescription", 1, |cx, t, a| set_desc(cx, t, a, false));
    method(vm, p, "addIceCandidate", 0, add_ice);
    method(vm, p, "getStats", 0, |cx, t, _| {
        let tid = peer_this(cx, t)?;
        promise_note(cx, move |vm, h| stats_report(vm, h, tid))
    });
    method(vm, p, "close", 0, |cx, t, _| close_pc(cx, t));
    method(vm, p, "createDataChannel", 1, |cx, t, a| {
        let tid = peer_this(cx, t)?;
        crate::rtc_dc_js::create(cx, tid, arg(a, 0), arg(a, 1))
    });
    method(vm, p, "addTrack", 1, add_track);
    method(vm, p, "removeTrack", 1, remove_track);
    method(vm, p, "addTransceiver", 1, add_transceiver);
    method(vm, p, "getTransceivers", 0, |cx, t, _| part_list(cx, t, 0));
    method(vm, p, "getSenders", 0, |cx, t, _| part_list(cx, t, 1));
    method(vm, p, "getReceivers", 0, |cx, t, _| part_list(cx, t, 2));
    method(vm, p, "restartIce", 0, |cx, t, _| { peer_this(cx, t)?; Ok(JsValue::UNDEFINED) });
    method(vm, p, "getConfiguration", 0, |cx, t, _| {
        peer_this(cx, t)?;
        let o = cx.vm.new_object();
        let (servers, all, bal, req) = (cx.vm.new_array(vec![]), cx.vm.new_string("all"), cx.vm.new_string("balanced"), cx.vm.new_string("require"));
        for (k, v) in [("iceServers", JsValue::from_obj(servers)), ("iceTransportPolicy", all), ("bundlePolicy", bal), ("rtcpMuxPolicy", req)] {
            field(cx.vm, o, k, v);
        }
        Ok(JsValue::from_obj(o))
    });
    accessor(vm, p, "signalingState", Some(|cx, t, _| state_str(cx, t, |p| p.signaling_state().as_str())), None);
    accessor(vm, p, "iceGatheringState", Some(|cx, t, _| state_str(cx, t, |p| p.ice_gathering_state().as_str())), None);
    accessor(vm, p, "iceConnectionState", Some(|cx, t, _| state_str(cx, t, |p| p.ice_connection_state().as_str())), None);
    accessor(vm, p, "connectionState", Some(|cx, t, _| state_str(cx, t, |p| p.connection_state().as_str())), None);
    accessor(vm, p, "localDescription", Some(|cx, t, _| desc_get(cx, t, 0)), None);
    accessor(vm, p, "remoteDescription", Some(|cx, t, _| desc_get(cx, t, 1)), None);
    accessor(vm, p, "currentLocalDescription", Some(|cx, t, _| desc_get(cx, t, 2)), None);
    accessor(vm, p, "currentRemoteDescription", Some(|cx, t, _| desc_get(cx, t, 3)), None);
    accessor(vm, p, "pendingLocalDescription", Some(|cx, t, _| desc_get(cx, t, 4)), None);
    accessor(vm, p, "pendingRemoteDescription", Some(|cx, t, _| desc_get(cx, t, 5)), None);
    accessor(vm, p, "canTrickleIceCandidates", Some(|cx, t, _| { peer_this(cx, t)?; Ok(JsValue::TRUE) }), None);
    accessor(vm, p, "sctp", Some(|cx, t, _| { peer_this(cx, t)?; Ok(JsValue::NULL) }), None);
    handlers!(vm, p, 0, 1, 2, 3, 4, 5, 6, 7, 8);
}

// ----- Events -----

/// The `track` event's fields: the receiver track's wrapper, its remote streams, and the
/// transceiver and receiver wrappers.
fn track_fields(vm: &mut Vm, h: &mut WebHost, tid: u64, transceiver: u64, track: makepad_web_rtc::TrackId, stream_ids: &[String]) -> Option<Vec<(&'static str, JsValue)>> {
    let pc = pc_ref(h, tid)?;
    let tr = pc.transceivers().iter().find(|x| x.id == transceiver)?.clone();
    let track = pc.track_by_id(track)?;
    let (track_tid, track_obj) = crate::media_devices_js::wrap_track(vm, h, track, false);
    let mut streams = Vec::new();
    for sid in stream_ids {
        let known = h.sub.rtc.peers[&tid].remote_streams.get(sid).copied().filter(|s| h.sub.rtc.streams.contains_key(s));
        let s = match known {
            Some(s) => {
                let mut tids = h.sub.rtc.streams[&s].tracks.clone();
                if !tids.contains(&track_tid) { tids.push(track_tid); crate::media_devices_js::set_stream_tracks(vm, h, s, tids); }
                s
            }
            None => {
                let proto = h.protos["MediaStream"];
                let (s, _) = crate::media_devices_js::new_stream_obj(vm, h, proto, sid.clone(), vec![track_tid]);
                if let Some(p) = h.sub.rtc.peers.get_mut(&tid) { p.remote_streams.insert(sid.clone(), s); }
                s
            }
        };
        streams.push(JsValue::from_obj(h.sub.rtc.streams[&s].obj));
    }
    let streams = JsValue::from_obj(vm.new_array(streams));
    let receiver = part_obj(vm, h, tid, Part::Receiver, tr.receiver.id);
    let transceiver = part_obj(vm, h, tid, Part::Transceiver, tr.id);
    Some(vec![("receiver", receiver), ("track", JsValue::from_obj(track_obj)), ("streams", streams), ("transceiver", transceiver)])
}

/// Delivers one engine event of connection `tid` (skipped once script closed it).
pub(crate) fn deliver_peer_event(cx: &mut JsContext, tid: u64, ev: RtcEvent) -> JsResult<()> {
    let Some(obj) = with_host(cx, |_, h| Ok(h.sub.rtc.peers.get(&tid).filter(|p| !p.closed).map(|p| p.obj)))? else { return Ok(()) };
    let simple = |k| (k, "Event");
    let (kind, class) = match &ev {
        RtcEvent::NegotiationNeeded => simple("negotiationneeded"),
        RtcEvent::SignalingStateChange(_) => simple("signalingstatechange"),
        RtcEvent::IceGatheringStateChange(_) => simple("icegatheringstatechange"),
        RtcEvent::IceConnectionStateChange(_) => simple("iceconnectionstatechange"),
        RtcEvent::ConnectionStateChange(_) => simple("connectionstatechange"),
        RtcEvent::IceCandidate(_) => ("icecandidate", "RTCPeerConnectionIceEvent"),
        RtcEvent::Track { .. } => ("track", "RTCTrackEvent"),
        _ => return crate::rtc_dc_js::deliver(cx, tid, obj, ev),
    };
    let fields = with_host(cx, |vm, h| Ok(match &ev {
        RtcEvent::IceCandidate(c) => {
            let cand = c.as_ref().map_or(JsValue::NULL, |c| candidate_obj(vm, h, c));
            vec![("candidate", cand), ("url", JsValue::NULL)]
        }
        RtcEvent::Track { transceiver_id, track_id, stream_ids, .. } => {
            match track_fields(vm, h, tid, *transceiver_id, *track_id, stream_ids) { Some(f) => f, None => return Ok(None) }
        }
        _ => Vec::new(),
    }).map(Some))?;
    let Some(fields) = fields else { return Ok(()) };
    fire(cx, obj, kind, class, &fields)
}

/// Installs the `RTC*` interfaces when WebRTC is enabled for this runtime.
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let c = &h.config.rtc_config;
    if !c.enable_webrtc || c.webrtc_policy == WebRtcPolicy::Disabled { return; }
    install_desc_cand(vm, h);
    install_stats(vm, h);
    install_parts(vm, h);
    for name in ["RTCPeerConnectionIceEvent", "RTCTrackEvent", "RTCDataChannelEvent"] {
        define_interface(vm, h, name, "Event", illegal);
    }
    crate::rtc_dc_js::install(vm, h);
    install_pc(vm, h);
}

