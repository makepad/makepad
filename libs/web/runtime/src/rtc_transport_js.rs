//! `RTCSctpTransport`, `RTCDtlsTransport`, `RTCIceTransport`, `RTCIceCandidatePair` and
//! `RTCCertificate`.
//!
//! Everything of a connection goes over one transport (BUNDLE), so a connection has one wrapper of
//! each. They are cached in its wrapper's `extra` object, and hold on to it by their own.

use crate::events_js::event_handlers;
use crate::js_host::{member, accessor, field, internal, method, own, host_parts, with_host, Capability, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal};
use crate::rtc_js::{
    enforce_range, extra, fire, need_args, new_plain, new_target, pc_ref, promise_note, required, rtc_err, target, Layer, Owner,
    States, TransportRec,
};
use crate::rtc_peer_js::candidate_info_obj;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_rtc::{CandidateInfo, IceParameters, RtcCertificate, RtcError, RtcPeerConnection};

impl Layer {
    fn interface(self) -> &'static str {
        match self { Layer::Dtls => "RTCDtlsTransport", Layer::Ice => "RTCIceTransport", Layer::Sctp => "RTCSctpTransport" }
    }
}

/// The wrapper of one layer of connection `tid`'s transport, made on first use.
pub(crate) fn transport_obj(vm: &mut Vm, h: &mut WebHost, tid: u64, layer: Layer) -> JsValue {
    if let Some(known) = known_transport(vm, h, tid, layer) { return JsValue::from_obj(known); }
    let pc = h.sub.rtc.peers[&tid].obj;
    let proto = h.proto(vm, layer.interface());
    let (id, obj) = new_target(vm, h, proto, Owner::Transport, JsValue::from_obj(pc));
    h.sub.rtc.transports.insert(id, TransportRec { layer, peer: tid });
    if let Some(cache) = extra(vm, pc).as_obj() { field(vm, cache, layer.interface(), JsValue::from_obj(obj)); }
    JsValue::from_obj(obj)
}

/// The wrapper, when script asked for it before. Nobody listens to another one.
fn known_transport(vm: &mut Vm, h: &WebHost, tid: u64, layer: Layer) -> Option<ObjId> {
    let cache = extra(vm, h.sub.rtc.peers.get(&tid)?.obj).as_obj()?;
    own(vm, cache, layer.interface()).as_obj()
}

/// Fires a plain event at a layer of connection `tid`'s transport.
pub(crate) fn fire_at(cx: &mut JsContext, tid: u64, layer: Layer, kind: &str) -> JsResult<()> {
    match with_host(cx, |vm, h| Ok(known_transport(vm, h, tid, layer)))? {
        Some(obj) => fire(cx, obj, kind, "Event", &[]),
        None => Ok(()),
    }
}

/// `error` at the DTLS transport.
pub(crate) fn fire_dtls_error(cx: &mut JsContext, tid: u64, failure: makepad_web_rtc::DtlsFailure) -> JsResult<()> {
    let Some(obj) = with_host(cx, |vm, h| Ok(known_transport(vm, h, tid, Layer::Dtls)))? else { return Ok(()) };
    let alert = match failure {
        makepad_web_rtc::DtlsFailure::Dtls { received_alert: Some(alert) } => vec![("receivedAlert", f64::from(alert))],
        _ => Vec::new(),
    };
    let error = with_host(cx, |vm, h| Ok(crate::rtc_events_js::rtc_error(vm, h, failure.as_str(), "the DTLS transport failed", &alert)))?;
    fire(cx, obj, "error", "RTCErrorEvent", &[("error", error)])
}

/// Runs `f` with the transport's connection: its wrapper's id, and the engine's unless that is gone.
fn with_transport<R>(
    cx: &mut JsContext, t: JsValue, layer: Layer, f: impl FnOnce(&mut Vm, &mut WebHost, u64) -> JsResult<R>,
) -> JsResult<R> {
    let (vm, h) = host_parts(cx)?;
    let id = target(vm, h, t, |r, id| r.transports.get(&id).is_some_and(|x| x.layer == layer)).ok_or_else(|| vm.type_error("Illegal invocation"))?;
    let peer = h.sub.rtc.transports[&id].peer;
    f(vm, h, peer)
}

fn state(cx: &mut JsContext, t: JsValue, layer: Layer, f: fn(&States) -> &'static str) -> JsResult<JsValue> {
    with_transport(cx, t, layer, |vm, h, tid| {
        let s = h.sub.rtc.peers.get(&tid).map_or("closed", |p| f(&p.states));
        Ok(vm.new_string(s))
    })
}

fn candidates(cx: &mut JsContext, t: JsValue, of: fn(&RtcPeerConnection) -> Vec<CandidateInfo>) -> JsResult<JsValue> {
    with_transport(cx, t, Layer::Ice, |vm, h, tid| {
        let list = pc_ref(h, tid).map(of).unwrap_or_default();
        let count = list.len();
        for c in &list { let v = candidate_info_obj(vm, h, c); vm.temp_roots.push(v); }
        let items = vm.temp_roots.split_off(vm.temp_roots.len() - count);
        Ok(JsValue::from_obj(vm.new_array(items)))
    })
}

fn ice_parameters(cx: &mut JsContext, t: JsValue, of: fn(&RtcPeerConnection) -> Option<IceParameters>) -> JsResult<JsValue> {
    with_transport(cx, t, Layer::Ice, |vm, h, tid| {
        let Some(p) = pc_ref(h, tid).and_then(of) else { return Ok(JsValue::NULL) };
        let (o, ufrag, password) = (vm.new_object(), vm.new_string(&p.username_fragment), vm.new_string(&p.password));
        field(vm, o, "usernameFragment", ufrag);
        field(vm, o, "password", password);
        Ok(JsValue::from_obj(o))
    })
}

/// `getSelectedCandidatePair()`: one object for as long as the pair stays.
fn selected_pair(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    with_transport(cx, t, Layer::Ice, |vm, h, tid| {
        let Some(pair) = pc_ref(h, tid).and_then(|p| p.selected_candidate_pair()) else { return Ok(JsValue::NULL) };
        let cache = extra(vm, h.sub.rtc.peers[&tid].obj).as_obj().expect("peer cache");
        let name = format!("{} {}", pair.local.init.candidate, pair.remote.init.candidate);
        let last = own(vm, cache, "pair");
        if last.is_object() {
            let of = internal(vm, last, 2);
            if of.as_str_id().is_some_and(|s| *vm.str_of(s) == *name) { return Ok(last); }
        }
        let local = candidate_info_obj(vm, h, &pair.local);
        vm.temp_roots.push(local);
        let remote = candidate_info_obj(vm, h, &pair.remote);
        vm.temp_roots.push(remote);
        let name = vm.new_string(&name);
        let v = new_plain(vm, h, "RTCIceCandidatePair", |c| c.pair, 0, vec![local, remote, name]);
        vm.temp_roots.truncate(vm.temp_roots.len() - 2);
        field(vm, cache, "pair", v);
        Ok(v)
    })
}

fn pair_side(cx: &mut JsContext, t: JsValue, side: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    if dyn_id(vm, t, h.sub.rtc.classes.expect("rtc installed").pair).is_none() { return Err(vm.type_error("Illegal invocation")); }
    Ok(internal(vm, t, side))
}

// ----- RTCCertificate -----

pub(crate) fn certificate_obj(vm: &mut Vm, h: &mut WebHost, certificate: RtcCertificate) -> JsValue {
    let id = h.fresh_id();
    h.sub.rtc.certificates.insert(id, certificate);
    new_plain(vm, h, "RTCCertificate", |c| c.certificate, id, vec![])
}

pub(crate) fn certificate_of(vm: &Vm, h: &WebHost, v: JsValue) -> Option<RtcCertificate> {
    dyn_id(vm, v, h.sub.rtc.classes?.certificate).and_then(|id| h.sub.rtc.certificates.get(&id)).cloned()
}

fn this_certificate(cx: &mut JsContext, t: JsValue) -> JsResult<RtcCertificate> {
    with_host(cx, |vm, h| certificate_of(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation")))
}

/// `RTCPeerConnection.generateCertificate(keygenAlgorithm)`: ECDSA on P-256.
pub(crate) fn generate_certificate(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    Capability::catch(cx, |cx| {
        need_args(cx, a, 1)?;
        let algorithm = a[0];
        let name = if algorithm.is_object() { required(cx, algorithm, "name")? } else { algorithm };
        let name = cx.to_string(name)?.to_string();
        let expires = member(cx, algorithm, "expires")?;
        let expires = if expires.is_undefined() { None } else { Some(enforce_range(cx, expires, 9_007_199_254_740_991.0, "expires")? as u64) };
        let refused = if name.eq_ignore_ascii_case("ECDSA") {
            let curve = required(cx, algorithm, "namedCurve")?;
            let curve = cx.to_string(curve)?.to_string();
            (curve != "P-256").then(|| format!("no certificates on the curve {curve}"))
        } else { Some(format!("no certificates with {name} keys")) };
        if let Some(why) = refused { return with_host(cx, |vm, h| Err(rtc_err(vm, h, RtcError::NotSupportedError(why)))); }
        promise_note(cx, move |vm, h| Ok(certificate_obj(vm, h, RtcCertificate::generate(expires)?)))
    })
}

// ----- Installation -----

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let s = define_interface(vm, h, "RTCSctpTransport", "EventTarget", illegal);
    accessor(vm, s, "transport", Some(|cx, t, _| with_transport(cx, t, Layer::Sctp, |vm, h, tid| Ok(transport_obj(vm, h, tid, Layer::Dtls)))), None);
    accessor(vm, s, "state", Some(|cx, t, _| state(cx, t, Layer::Sctp, |s| s.sctp.as_str())), None);
    accessor(vm, s, "maxMessageSize", Some(|cx, t, _| with_transport(cx, t, Layer::Sctp, |_, h, tid| {
        Ok(pc_ref(h, tid).and_then(|p| p.sctp_transport()).map_or(JsValue::NULL, |s| JsValue::number(s.max_message_size as f64)))
    })), None);
    accessor(vm, s, "maxChannels", Some(|cx, t, _| with_transport(cx, t, Layer::Sctp, |_, h, tid| {
        let channels = pc_ref(h, tid).and_then(|p| p.sctp_transport()).and_then(|s| s.max_channels);
        Ok(channels.map_or(JsValue::NULL, |n| JsValue::from_i32(n.into())))
    })), None);
    event_handlers!(vm, s; "statechange");

    let d = define_interface(vm, h, "RTCDtlsTransport", "EventTarget", illegal);
    accessor(vm, d, "iceTransport", Some(|cx, t, _| with_transport(cx, t, Layer::Dtls, |vm, h, tid| Ok(transport_obj(vm, h, tid, Layer::Ice)))), None);
    accessor(vm, d, "state", Some(|cx, t, _| state(cx, t, Layer::Dtls, |s| s.dtls.as_str())), None);
    method(vm, d, "getRemoteCertificates", 0, |cx, t, _| with_transport(cx, t, Layer::Dtls, |vm, h, tid| {
        let list = pc_ref(h, tid).map(|p| p.remote_certificates()).unwrap_or_default();
        let certificates = list.into_iter().map(|der| JsValue::from_obj(vm.new_array_buffer(der))).collect();
        Ok(JsValue::from_obj(vm.new_array(certificates)))
    }));
    event_handlers!(vm, d; "statechange", "error");

    let i = define_interface(vm, h, "RTCIceTransport", "EventTarget", illegal);
    accessor(vm, i, "role", Some(|cx, t, _| with_transport(cx, t, Layer::Ice, |vm, h, tid| {
        let role = pc_ref(h, tid).map_or("unknown", |p| p.ice_role());
        Ok(vm.new_string(role))
    })), None);
    accessor(vm, i, "component", Some(|cx, t, _| with_transport(cx, t, Layer::Ice, |vm, _, _| Ok(vm.new_string("rtp")))), None);
    accessor(vm, i, "state", Some(|cx, t, _| state(cx, t, Layer::Ice, |s| s.ice.as_str())), None);
    accessor(vm, i, "gatheringState", Some(|cx, t, _| state(cx, t, Layer::Ice, |s| s.gathering.as_str())), None);
    method(vm, i, "getLocalCandidates", 0, |cx, t, _| candidates(cx, t, |p| p.local_ice_candidates()));
    method(vm, i, "getRemoteCandidates", 0, |cx, t, _| candidates(cx, t, |p| p.remote_ice_candidates()));
    method(vm, i, "getSelectedCandidatePair", 0, |cx, t, _| selected_pair(cx, t));
    method(vm, i, "getLocalParameters", 0, |cx, t, _| ice_parameters(cx, t, |p| p.local_ice_parameters()));
    method(vm, i, "getRemoteParameters", 0, |cx, t, _| ice_parameters(cx, t, |p| p.remote_ice_parameters()));
    event_handlers!(vm, i; "statechange", "gatheringstatechange", "selectedcandidatepairchange");

    let p = define_interface(vm, h, "RTCIceCandidatePair", "", illegal);
    accessor(vm, p, "local", Some(|cx, t, _| pair_side(cx, t, 0)), None);
    accessor(vm, p, "remote", Some(|cx, t, _| pair_side(cx, t, 1)), None);

    let c = define_interface(vm, h, "RTCCertificate", "", illegal);
    accessor(vm, c, "expires", Some(|cx, t, _| Ok(JsValue::number(this_certificate(cx, t)?.expires().floor()))), None);
    method(vm, c, "getFingerprints", 0, |cx, t, _| {
        let prints = this_certificate(cx, t)?.fingerprints();
        let vm = &mut *cx.vm;
        let mark = vm.temp_roots.len();
        for (algorithm, value) in prints {
            let o = vm.new_object();
            vm.temp_roots.push(JsValue::from_obj(o));
            let algorithm = vm.new_string(algorithm);
            field(vm, o, "algorithm", algorithm);
            let value = vm.new_string(&value);
            field(vm, o, "value", value);
        }
        let list = vm.temp_roots.split_off(mark);
        Ok(JsValue::from_obj(vm.new_array(list)))
    });
}
