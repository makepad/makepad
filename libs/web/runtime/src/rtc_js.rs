//! WebRTC and media-capture host state behind `navigator.mediaDevices`, `MediaStream`,
//! `MediaStreamTrack` (`media_devices_js.rs`), `RTCPeerConnection` (`rtc_peer_js.rs`), its
//! transceivers (`rtc_rtp_js.rs`), transports (`rtc_transport_js.rs`) and events
//! (`rtc_events_js.rs`), and `RTCDataChannel` (`rtc_dc_js.rs`), over one per-document
//! `makepad_web_rtc::RtcEngine`.
//!
//! Exposure is strictly opt-in: `RTC*` interfaces exist only when `RuntimeConfig::rtc_config`
//! enables WebRTC, and `navigator.mediaDevices` only in a secure context. Camera and microphone
//! open only after the user's grant (`PageCommand::MediaPermissionDecision`), and every capture
//! stops on revoke, navigation and drop.
//!
//! Wrappers are `HostClass::EventTargetObj` objects with slots `[token, extra]`: collecting the
//! token (an `RtcWrapperToken`) drops the record behind its wrapper. Open peer connections, open
//! data channels and live tracks are GC roots; closed or ended ones are not.
//!
//! Cost on the UI thread: each turn drains every open peer connection's event queue (a channel
//! drain each), then runs at most one operation of its chain, and checks live tracks for an end or
//! a mute; nothing blocks. Transport and media work run on the engine's own threads.

use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_js::Capability;
use crate::js_host::{field, member, set_slot, host_parts, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use crate::RuntimeEvent;
use makepad_js::error::{JsException, JsResult};
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId};
use makepad_web_dom::NodeId;
use makepad_web_rtc::{
    DataChannelId, DataChannelState, DtlsTransportState, IceConnectionState, IceGatheringState, MediaStreamTrack, OperationId,
    PeerConnectionState, RtcCertificate, RtcEngine, RtcError, RtcEvent, RtcPeerConnection, SctpTransportState, TrackId, TrackKind, TrackReadyState,
};
use makepad_web_types::rtc::{
    ActiveCaptureState, AudioCaptureParams, MediaDeviceKind, MediaDevicePolicy, PermissionScope, VideoCaptureParams,
};
use makepad_web_types::PageCommand;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How often a turn comes while a peer connection is open or a capture is live.
const LIVE_TICK: Duration = Duration::from_millis(8);

crate::js_host::class_group!(pub(crate) RtcClasses {
    token: "RtcWrapperToken", desc: "RTCSessionDescription", cand: "RTCIceCandidate",
    transceiver: "RTCRtpTransceiver", sender: "RTCRtpSender", receiver: "RTCRtpReceiver",
    stats: "RTCStatsReport", device: "MediaDeviceInfo", certificate: "RTCCertificate",
    pair: "RTCIceCandidatePair",
});

/// Which wrapper a collected token stood for.
#[derive(Clone, Copy)]
pub(crate) enum Owner { Devices, Stream(u64), Track(u64), Peer(u64), Channel(u64), Transport(u64), Dtmf(u64) }

pub(crate) struct StreamRec { pub obj: ObjId, pub id: String, pub tracks: Vec<u64> }

pub(crate) struct TrackRec {
    pub obj: ObjId,
    pub track: Arc<MediaStreamTrack>,
    /// A camera or microphone capture (or a clone of one), as opposed to a remote track.
    pub local: bool,
    /// Its `ended` event was fired, or script stopped it (which fires none).
    pub ended_seen: bool,
    /// Whether script was told that it is muted.
    pub muted_seen: bool,
}

/// The states of a connection as its events told script.
#[derive(Clone, Copy)]
pub(crate) struct States {
    pub gathering: IceGatheringState,
    pub ice: IceConnectionState,
    pub connection: PeerConnectionState,
    pub dtls: DtlsTransportState,
    pub sctp: SctpTransportState,
}

impl States {
    pub const NEW: Self = Self {
        gathering: IceGatheringState::New, ice: IceConnectionState::New, connection: PeerConnectionState::New,
        dtls: DtlsTransportState::New, sctp: SctpTransportState::Connecting,
    };

    /// `close()` fires no events.
    pub fn close(&mut self) {
        (self.ice, self.connection) = (IceConnectionState::Closed, PeerConnectionState::Closed);
        (self.dtls, self.sctp) = (DtlsTransportState::Closed, SctpTransportState::Closed);
    }
}

/// The wrappers of the one transport that a connection's media and channels share.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Layer { Dtls, Ice, Sctp }

pub(crate) struct TransportRec { pub layer: Layer, pub peer: u64 }

pub(crate) struct PeerRec {
    pub doc: NodeId,
    pub obj: ObjId,
    /// The engine's id for the connection.
    pub pc: u64,
    pub closed: bool,
    pub states: States,
    /// The promises of the operations chain.
    pub operations: HashMap<OperationId, Capability>,
    pub channels: HashMap<DataChannelId, u64>,
    /// The streams remote descriptions ever named: an id means the same stream for good.
    pub remote_streams: HashMap<String, u64>,
}

/// The engine's `DataChannelMeta` has the rest.
pub(crate) struct ChannelRec {
    pub obj: ObjId,
    pub peer: u64,
    pub dc: DataChannelId,
    /// As the last event told script.
    pub state: DataChannelState,
    pub binary_blob: bool,
}

/// A `getUserMedia` call waiting for the user's answer.
#[derive(Clone)]
pub(crate) struct PendingGum {
    pub cap: Capability,
    /// The origin of the document that asked, which the answer is for.
    pub origin: String,
    pub video: Option<VideoCaptureParams>,
    pub audio: Option<AudioCaptureParams>,
}

/// What the next turn delivers to script.
pub(crate) enum RtcNote {
    Fire(ObjId, &'static str),
    Settle(Capability, Result<JsValue, RtcError>),
    Peer(u64, RtcEvent),
    /// The next tone of a connection's sender is due.
    Tone(u64, u64),
}

#[derive(Default)]
pub(crate) struct RtcHostState {
    pub classes: Option<RtcClasses>,
    pub engine: Option<RtcEngine>,
    pub tokens: HashMap<u64, Owner>,
    pub devices: Option<ObjId>,
    pub streams: HashMap<u64, StreamRec>,
    pub tracks: HashMap<u64, TrackRec>,
    /// Engine track id to wrapper id, so one track keeps one wrapper.
    pub track_ids: HashMap<TrackId, u64>,
    pub peers: HashMap<u64, PeerRec>,
    pub channels: HashMap<u64, ChannelRec>,
    pub transports: HashMap<u64, TransportRec>,
    /// `RTCDTMFSender` wrappers: their connections and senders.
    pub dtmfs: HashMap<u64, (u64, u64)>,
    /// When, on the page's clock, the next tone of a connection's sender is due.
    pub tones: Vec<(f64, u64, u64)>,
    pub certificates: HashMap<u64, RtcCertificate>,
    /// WebAudio tracks that connections have: their wrappers, and the engine's view of them.
    pub web_audio: HashMap<u64, (ObjId, Arc<MediaStreamTrack>)>,
    pub notes: VecDeque<RtcNote>,
    pub prompts: HashMap<u64, PendingGum>,
    pub next_request: u64,
    /// The origins that captured here, frames' among them, each with the kinds of device: those a
    /// revocation is for.
    pub capturing: HashSet<(String, MediaDeviceKind)>,
    pub last_capture: ActiveCaptureState,
    /// A capture may have changed (opened or stopped by script): sync on the next turn.
    pub capture_dirty: bool,
}

pub(crate) fn rtc(h: &mut WebHost) -> &mut RtcHostState { &mut h.sub.rtc }

/// The page's origin, which its engine decides by. A frame's document has its own.
pub(crate) fn origin(h: &WebHost) -> String { h.page.origin.to_string() }

/// This document's engine, made on first use.
pub(crate) fn engine(h: &mut WebHost) -> &mut RtcEngine {
    if h.sub.rtc.engine.is_none() {
        let e = RtcEngine::new(origin(h), h.config.rtc_config.clone(), h.config.media_device_policy, h.config.media_device_host.clone());
        h.sub.rtc.engine = Some(e);
    }
    h.sub.rtc.engine.as_mut().expect("engine made above")
}

/// The engine's connection behind wrapper `tid`, which answers script after `close()` too.
pub(crate) fn pc_ref(h: &WebHost, tid: u64) -> Option<&RtcPeerConnection> {
    let pc = h.sub.rtc.peers.get(&tid)?.pc;
    h.sub.rtc.engine.as_ref()?.peer(pc)
}

pub(crate) fn pc_mut(h: &mut WebHost, tid: u64) -> Option<&mut RtcPeerConnection> {
    let pc = h.sub.rtc.peers.get(&tid)?.pc;
    h.sub.rtc.engine.as_mut()?.peer_mut(pc)
}

/// The engine's connection behind wrapper `tid`, while it is open.
pub(crate) fn live_pc(h: &mut WebHost, tid: u64) -> Result<&mut RtcPeerConnection, RtcError> {
    let open = h.sub.rtc.peers.get(&tid).is_some_and(|p| !p.closed);
    pc_mut(h, tid).filter(|_| open).ok_or_else(|| RtcError::InvalidStateError("The RTCPeerConnection is closed".into()))
}

/// The page's clock in ms since the Unix epoch, no finer than `performance.now()`.
pub(crate) fn page_time(h: &WebHost) -> f64 { h.clock.time_origin_ms() + h.clock.coarsened_now() }

/// What to add to the engine's times, which are the system's, for those of the page.
pub(crate) fn clock_shift(h: &WebHost) -> f64 {
    page_time(h) - SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// The exception for an engine error.
pub(crate) fn rtc_err(vm: &mut Vm, h: &mut WebHost, e: RtcError) -> JsException {
    match &e {
        RtcError::TypeError(m) => vm.type_error(m),
        RtcError::RangeError(m) => vm.range_error(m),
        RtcError::SdpSyntaxError { line, message } => {
            let error = crate::rtc_events_js::rtc_error(vm, h, "sdp-syntax-error", message, &[("sdpLineNumber", f64::from(*line))]);
            JsException::Thrown(error)
        }
        _ => h.dom_exception(vm, e.dom_name(), e.message()),
    }
}

// ----- WebIDL conversions -----

pub(crate) fn need_args(cx: &mut JsContext, a: &[JsValue], n: usize) -> JsResult<()> {
    if a.len() >= n { return Ok(()); }
    Err(cx.vm.type_error(&format!("{n} argument{} required, but only {} present", if n == 1 { "" } else { "s" }, a.len())))
}

/// A dictionary argument: an object, or nothing.
pub(crate) fn dictionary(cx: &mut JsContext, v: JsValue, name: &str) -> JsResult<()> {
    if v.is_nullish() || v.is_object() { Ok(()) } else { Err(cx.vm.type_error(&format!("not an {name}"))) }
}

pub(crate) fn required(cx: &mut JsContext, dict: JsValue, key: &str) -> JsResult<JsValue> {
    let v = member(cx, dict, key)?;
    if v.is_undefined() { Err(cx.vm.type_error(&format!("{key} is required"))) } else { Ok(v) }
}

/// A `DOMString` member.
pub(crate) fn text(cx: &mut JsContext, dict: JsValue, key: &str) -> JsResult<Option<String>> {
    let v = member(cx, dict, key)?;
    if v.is_undefined() { Ok(None) } else { Ok(Some(cx.to_string(v)?.to_string())) }
}

/// A `DOMString?` member.
pub(crate) fn nullable_text(cx: &mut JsContext, dict: JsValue, key: &str) -> JsResult<Option<String>> {
    let v = member(cx, dict, key)?;
    if v.is_nullish() { Ok(None) } else { Ok(Some(cx.to_string(v)?.to_string())) }
}

pub(crate) fn flag(cx: &mut JsContext, dict: JsValue, key: &str) -> JsResult<Option<bool>> {
    let v = member(cx, dict, key)?;
    Ok((!v.is_undefined()).then(|| cx.vm.truthy(v)))
}

/// An `[EnforceRange]` integer of at most `max`.
pub(crate) fn enforce_range(cx: &mut JsContext, v: JsValue, max: f64, name: &str) -> JsResult<f64> {
    let n = cx.to_number(v)?.trunc();
    if !(0.0..=max).contains(&n) { return Err(cx.vm.type_error(&format!("{name} is out of range"))); }
    Ok(n + 0.0)
}

pub(crate) fn unsigned_short(cx: &mut JsContext, v: JsValue) -> JsResult<u16> { Ok(cx.to_uint32(v)? as u16) }

/// An enumeration value by its name.
pub(crate) fn one_of<T: Copy>(cx: &mut JsContext, v: JsValue, values: &[(&str, T)], name: &str) -> JsResult<T> {
    let s = cx.to_string(v)?.to_string();
    values.iter().find(|(n, _)| *n == s).map(|(_, v)| *v).ok_or_else(|| cx.vm.type_error(&format!("'{s}' is not a valid {name}")))
}

/// A `sequence<>`. Its items stay rooted until the caller's mark is reset.
pub(crate) fn sequence(cx: &mut JsContext, v: JsValue, name: &str) -> JsResult<Vec<JsValue>> {
    cx.iterable_to_list(v)?.ok_or_else(|| cx.vm.type_error(&format!("{name} is not a sequence")))
}

/// Copies the grants the host keeps for origin `o` into the engine's ledger; returns the kinds
/// the host remembers as denied.
pub(crate) fn mirror_grants_of(h: &mut WebHost, o: &str) -> Vec<MediaDeviceKind> {
    let Some(host) = h.config.media_device_host.clone() else { return Vec::new() };
    let mut denied = Vec::new();
    for kind in [MediaDeviceKind::AudioInput, MediaDeviceKind::VideoInput] {
        let scope = host.cached_permission(o, kind);
        engine(h).privacy_mut().sync_permission(o, kind, scope);
        if scope == Some(PermissionScope::Denied) { denied.push(kind); }
    }
    denied
}

/// A token whose collection tells the host that `owner`'s wrapper is gone.
pub(crate) fn new_token(vm: &mut Vm, h: &mut WebHost, owner: Owner) -> JsValue {
    let id = h.fresh_id();
    let r = rtc(h);
    r.tokens.insert(id, owner);
    let class_id = r.classes.expect("rtc installed").token;
    JsValue::from_obj(vm.alloc_host_object(None, class_id, id, vec![]))
}

/// An `EventTarget` wrapper with prototype `proto` and slots `[token, extra]`.
pub(crate) fn new_target(vm: &mut Vm, h: &mut WebHost, proto: ObjId, owner: impl FnOnce(u64) -> Owner, extra: JsValue) -> (u64, ObjId) {
    let tid = h.fresh_id();
    vm.temp_roots.push(extra);
    let token = new_token(vm, h, owner(tid));
    vm.temp_roots.push(token);
    h.host_event_targets.insert(tid, Vec::new());
    if let Some(doc) = crate::frames_nav::caller_doc(vm, h) { h.events.target_owner_frame.insert(tid, doc); }
    let obj = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, tid, vec![token, extra]);
    vm.temp_roots.pop();
    vm.temp_roots.pop();
    (tid, obj.as_obj().expect("object"))
}

/// Sets a wrapper's `extra` slot.
pub(crate) fn set_extra(vm: &mut Vm, obj: ObjId, v: JsValue) {
    if let Some(internal) = vm.host_internal_mut(obj) {
        if internal.len() > 1 { internal[1] = v; }
    }
}

pub(crate) fn extra(vm: &Vm, obj: ObjId) -> JsValue { crate::js_host::internal(vm, JsValue::from_obj(obj), 1) }

/// The id of an RTC `EventTarget` wrapper whose record `has` knows.
pub(crate) fn target(vm: &Vm, h: &WebHost, t: JsValue, has: impl Fn(&RtcHostState, u64) -> bool) -> Option<u64> {
    h.try_id(vm, t, HostClass::EventTargetObj).filter(|&id| has(&h.sub.rtc, id))
}

/// A host object of dynamic class `class` with prototype `proto` and VM-traced slots `internal`.
pub(crate) fn new_plain(vm: &mut Vm, h: &mut WebHost, proto: &str, class: impl Fn(RtcClasses) -> HostClassId, data_id: u64, internal: Vec<JsValue>) -> JsValue {
    let class_id = class(h.sub.rtc.classes.expect("rtc installed"));
    JsValue::from_obj(vm.alloc_host_object(Some(h.proto(vm, proto)), class_id, data_id, internal))
}

/// A promise settled on the next turn with what `f` gives.
pub(crate) fn promise_note(cx: &mut JsContext, f: impl FnOnce(&mut Vm, &mut WebHost) -> Result<JsValue, RtcError>) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let (vm, h) = host_parts(cx)?;
    let r = f(vm, h);
    h.sub.rtc.notes.push_back(RtcNote::Settle(cap, r));
    Ok(cap.value())
}

/// Records whether the engine's live capture changed and, if so, tells the host.
pub(crate) fn sync_capture(h: &mut WebHost) -> Option<RuntimeEvent> {
    h.sub.rtc.capture_dirty = false;
    let state = h.sub.rtc.engine.as_ref()?.active_capture_state();
    if state == h.sub.rtc.last_capture { return None; }
    h.sub.rtc.last_capture = state;
    if let Some(host) = &h.config.media_device_host { host.on_capture_state_changed(state); }
    Some(RuntimeEvent::MediaCaptureStateChanged(state))
}

/// Fires `kind` (an `Event` of interface `class`) at `target`, with `fields` as its attributes.
pub(crate) fn fire(cx: &mut JsContext, target: ObjId, kind: &str, class: &str, fields: &[(&'static str, JsValue)]) -> JsResult<()> {
    cx.with_temp_roots(|cx| {
        cx.root(JsValue::from_obj(target));
        for (_, v) in fields { cx.root(*v); }
        let ev = with_host(cx, |vm, h| Ok(h.new_event(vm, class, LiveEvent::new(kind, false, false, JsValue::UNDEFINED)).1))?;
        cx.root(ev);
        if let Some(o) = ev.as_obj() {
            with_host(cx, |vm, h| {
                for (k, v) in fields {
                    // `MessageEvent` is not of this module, and has its attributes as own properties.
                    if class == "MessageEvent" { field(vm, o, k, *v); } else { set_slot(vm, h, o, k, *v); }
                }
                Ok(())
            })?;
        }
        dispatch(cx, JsValue::from_obj(target), ev).map(|_| ())
    })
}

impl RtcHostState {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        self.classes.is_some_and(|c| c.contains(class))
    }

    /// Roots what must outlive script references: `navigator.mediaDevices`, open peer connections
    /// with their operations and remote streams, open data channels, live tracks, pending prompts
    /// and queued notes.
    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        if let Some(o) = self.devices { tr.mark_obj(o); }
        for p in self.peers.values().filter(|p| !p.closed) {
            tr.mark_obj(p.obj);
            for cap in p.operations.values() { cap.trace(tr); }
            for s in p.remote_streams.values() {
                if let Some(s) = self.streams.get(s) { tr.mark_obj(s.obj); }
            }
        }
        for (obj, _) in self.web_audio.values() { tr.mark_obj(*obj); }
        for c in self.channels.values().filter(|c| c.state != DataChannelState::Closed) { tr.mark_obj(c.obj); }
        for t in self.tracks.values().filter(|t| t.track.ready_state() == TrackReadyState::Live) { tr.mark_obj(t.obj); }
        for g in self.prompts.values() { g.cap.trace(tr); }
        for n in &self.notes {
            match n {
                RtcNote::Fire(o, _) => tr.mark_obj(*o),
                RtcNote::Settle(cap, res) => {
                    cap.trace(tr);
                    if let Ok(v) = res { tr.mark_value(*v); }
                }
                RtcNote::Peer(..) | RtcNote::Tone(..) => {}
            }
        }
    }

    /// Every JS value an RTC host object holds is in its VM-traced slots.
    pub(crate) fn trace_object(&mut self, _class: HostClassId, _id: u64, _tr: &mut GcTracer<'_>) {}

    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        if self.classes.is_some_and(|c| c.certificate == class) { self.certificates.remove(&id); }
        if self.classes.is_none_or(|c| c.token != class) { return; }
        match self.tokens.remove(&id) {
            Some(Owner::Devices) => self.devices = None,
            Some(Owner::Stream(t)) => { self.streams.remove(&t); }
            Some(Owner::Track(t)) => {
                if let Some(r) = self.tracks.remove(&t) { self.track_ids.remove(&r.track.id()); }
            }
            Some(Owner::Peer(t)) => {
                if let Some(p) = self.peers.remove(&t) {
                    if let Some(e) = self.engine.as_mut() { e.close_peer(p.pc); }
                }
            }
            Some(Owner::Channel(t)) => {
                if let Some(c) = self.channels.remove(&t) {
                    if let Some(p) = self.peers.get_mut(&c.peer) { p.channels.remove(&c.dc); }
                }
            }
            Some(Owner::Transport(t)) => { self.transports.remove(&t); }
            Some(Owner::Dtmf(t)) => { self.dtmfs.remove(&t); }
            None => {}
        }
    }

    /// Stops every capture, closes every peer connection and drops all state; idempotent. Runs
    /// on document replacement and on drop.
    pub(crate) fn shutdown(&mut self) {
        if let Some(mut e) = self.engine.take() { e.shutdown_all(); }
        let classes = self.classes;
        *self = Self { classes, ..Self::default() };
    }

    /// The start of a navigation: as `shutdown`, and the tab's capture indicator goes dark at once.
    pub(crate) fn shutdown_with_events(&mut self, events: &mut Events) {
        let was = self.last_capture;
        self.shutdown();
        if was != ActiveCaptureState::default() {
            events.push(RuntimeEvent::MediaCaptureStateChanged(ActiveCaptureState::default()));
        }
    }

    pub(crate) fn has_pending_work(&self) -> bool {
        let chained = |p: &PeerRec| !p.closed && self.engine.as_ref().and_then(|e| e.peer(p.pc)).is_some_and(|pc| pc.has_pending_operations());
        !self.notes.is_empty() || self.capture_dirty || self.peers.values().any(chained)
    }

    pub(crate) fn next_wakeup(&self) -> Option<Duration> {
        if self.has_pending_work() { return Some(Duration::ZERO); }
        let live_pc = self.peers.values().any(|p| !p.closed);
        let live_capture = self.last_capture.camera_active || self.last_capture.mic_active;
        (live_pc || live_capture).then_some(LIVE_TICK)
    }

    /// What `step` has for script of every open peer connection.
    fn step_peers(&mut self, step: fn(&mut RtcPeerConnection) -> Vec<RtcEvent>) -> Vec<RtcNote> {
        let Some(engine) = self.engine.as_mut() else { return Vec::new() };
        let mut open: Vec<(u64, u64)> = self.peers.iter().filter(|(_, p)| !p.closed).map(|(&t, p)| (t, p.pc)).collect();
        open.sort_unstable();
        let mut notes = Vec::new();
        for (tid, pc) in open {
            let Some(p) = engine.peer_mut(pc) else { continue };
            notes.extend(step(p).into_iter().map(|ev| RtcNote::Peer(tid, ev)));
        }
        notes
    }

    /// Lets go of the WebAudio tracks that no connection sends any longer. One that an operation
    /// waits to send is known to the engine by its id only.
    fn release_web_audio(&mut self) {
        if self.peers.values().any(|p| !p.operations.is_empty()) { return; }
        let track_ids = &mut self.track_ids;
        self.web_audio.retain(|_, (_, track)| {
            let used = Arc::strong_count(track) > 1;
            if !used { track_ids.remove(&track.id()); }
            used
        });
    }

    /// `ended` for tracks whose source stopped without script asking (revoke, a remote end), and
    /// `mute` and `unmute` for the others.
    fn poll_tracks(&mut self) -> Vec<RtcNote> {
        let mut changed: Vec<(u64, ObjId, &'static str)> = Vec::new();
        for (&id, t) in &mut self.tracks {
            if t.ended_seen { continue; }
            let muted = t.track.muted();
            if t.track.ready_state() == TrackReadyState::Ended {
                t.ended_seen = true;
                changed.push((id, t.obj, "ended"));
            } else if t.muted_seen != muted {
                t.muted_seen = muted;
                changed.push((id, t.obj, if muted { "mute" } else { "unmute" }));
            }
        }
        changed.sort_unstable_by_key(|e| e.0);
        changed.into_iter().map(|(_, obj, kind)| RtcNote::Fire(obj, kind)).collect()
    }

    /// The tones that are due at `now`.
    fn due_tones(&mut self, now: f64) -> Vec<RtcNote> {
        let (due, later) = std::mem::take(&mut self.tones).into_iter().partition(|(at, _, _)| *at <= now);
        self.tones = later;
        due.into_iter().map(|(_, tid, sender)| RtcNote::Tone(tid, sender)).collect()
    }
}

/// The frame whose window has the wrapper `obj` (`Some(None)`: the page's), or `None` once the
/// document it was made for is gone.
fn owner_frame(vm: &Vm, h: &WebHost, obj: ObjId) -> Option<Option<NodeId>> {
    let id = h.try_id(vm, JsValue::from_obj(obj), HostClass::EventTargetObj);
    let Some(&doc) = id.and_then(|id| h.events.target_owner_frame.get(&id)).filter(|&&doc| doc != h.page.doc) else { return Some(None) };
    h.frames.frame_of_doc(doc).filter(|&frame| h.is_in_active_doc(frame)).map(Some)
}

/// Delivers `note` in the window it is for: what is made for a frame of another origin must not
/// lead its script to the page's intrinsics. One for a document that is gone is dropped.
fn deliver(cx: &mut JsContext, note: RtcNote) -> JsResult<()> {
    let frame = with_host(cx, |vm, h| {
        let frame = match &note {
            RtcNote::Fire(obj, _) => owner_frame(vm, h, *obj),
            RtcNote::Settle(cap, _) => h.frame_task_live(cap.owner()).then_some(cap.owner().frame),
            RtcNote::Peer(tid, _) | RtcNote::Tone(tid, _) => h.sub.rtc.peers.get(tid).and_then(|p| owner_frame(vm, h, p.obj)),
        };
        // An operation that has ended holds nothing any longer (`release_web_audio`).
        if let (None, RtcNote::Peer(tid, RtcEvent::OperationDone { id, .. })) = (frame, &note) {
            if let Some(p) = h.sub.rtc.peers.get_mut(tid) { p.operations.remove(id); }
        }
        Ok(frame)
    })?;
    let Some(frame) = frame else { return Ok(()) };
    crate::frames::with_frame(cx, Some(frame), |cx| deliver_here(cx, note))
}

fn deliver_here(cx: &mut JsContext, note: RtcNote) -> JsResult<()> {
    match note {
        RtcNote::Fire(obj, kind) => fire(cx, obj, kind, "Event", &[]),
        RtcNote::Settle(cap, res) => {
            cx.with_temp_roots(|cx| {
                cap.root(cx);
                let v = match res {
                    Ok(v) => Ok(cx.root(v)),
                    Err(e) => Err(with_host(cx, |vm, h| Ok(rtc_err(vm, h, e)))?),
                };
                cap.settle(cx, v).map(|_| ())
            })
        }
        RtcNote::Peer(tid, ev) => crate::rtc_peer_js::deliver_peer_event(cx, tid, ev),
        RtcNote::Tone(tid, sender) => crate::rtc_rtp_js::play_tone(cx, tid, sender),
    }
}

/// Bind both the host and the privacy check to the calling document.
pub(crate) fn open_as<R>(h: &mut WebHost, origin: &str, kinds: &[MediaDeviceKind], open: impl FnOnce(makepad_web_rtc::CaptureRequest<'_>) -> Result<R, RtcError>) -> Result<R, RtcError> {
    let opened = open(engine(h).capture_for(origin));
    if opened.is_ok() {
        h.sub.rtc.capturing.extend(kinds.iter().map(|&k| (origin.to_owned(), k)));
        h.sub.rtc.capture_dirty = true;
    }
    opened
}

/// The kinds of device that `video` and `audio` ask for.
pub(crate) fn asked_kinds(video: &Option<VideoCaptureParams>, audio: &Option<AudioCaptureParams>) -> Vec<MediaDeviceKind> {
    audio.iter().map(|_| MediaDeviceKind::AudioInput).chain(video.iter().map(|_| MediaDeviceKind::VideoInput)).collect()
}

/// Opens the camera and/or microphone with the grants of `origin`, and wraps the stream.
pub(crate) fn open_capture(vm: &mut Vm, h: &mut WebHost, origin: &str, video: Option<VideoCaptureParams>, audio: Option<AudioCaptureParams>) -> Result<JsValue, RtcError> {
    let wake: crate::WakeFn = h.config.wake.clone().unwrap_or_else(|| Arc::new(|| {}));
    let kinds = asked_kinds(&video, &audio);
    let stream = open_as(h, origin, &kinds, |e| e.open_local_capture(video, audio, wake))?;
    Ok(crate::media_devices_js::wrap_capture(vm, h, stream))
}

/// Close transports before dispatch. The wrapper can remain reachable from another
/// window even after its owner document has been replaced.
fn end_orphans(h: &mut WebHost) {
    let gone: Vec<_> = h.sub.rtc.peers.iter()
        .filter(|(_, p)| !p.closed && p.doc != h.page.doc && !h.is_active_doc(p.doc))
        .map(|(&id, _)| id).collect();
    for tid in gone { crate::rtc_peer_js::close_peer(&mut h.sub.rtc, tid); }
    if h.events.target_owner_frame.is_empty() { return; }
    for (id, t) in h.sub.rtc.tracks.iter().filter(|(_, t)| t.local && t.track.ready_state() == TrackReadyState::Live) {
        if h.events.target_owner_frame.get(id).is_some_and(|&doc| !h.is_active_doc(doc)) { t.track.stop(); }
    }
}

impl PageSession {
    /// One turn of WebRTC: peer connection events and ended tracks with the events, promises and
    /// callbacks they produce, then an operation of each connection, and the tab's capture state.
    pub(crate) fn step_rtc(&mut self, events: &mut Events) {
        let now = self.host.clock.now();
        if self.host.sub.rtc.classes.is_none() { return; }
        end_orphans(&mut self.host);
        let r = &mut self.host.sub.rtc;
        let mut batch = r.step_peers(RtcPeerConnection::poll_events);
        batch.splice(0..0, r.poll_tracks());
        r.release_web_audio();
        // What an operation did to a track comes ahead of the operation's end.
        batch.append(&mut std::mem::take(&mut r.notes).into());
        batch.append(&mut r.due_tones(now));
        self.deliver_notes(batch, events);
        let r = &mut self.host.sub.rtc;
        let mut batch = r.step_peers(RtcPeerConnection::run_operation);
        batch.splice(0..0, r.poll_tracks());
        self.deliver_notes(batch, events);
        if let Some(ev) = sync_capture(&mut self.host) { events.push(ev); }
    }

    /// Delivers `batch`. Every note is a task: what it resolved runs before the next. Notes queued
    /// meanwhile wait for the next turn. All are in the host's queue, where they are rooted.
    fn deliver_notes(&mut self, batch: Vec<RtcNote>, events: &mut Events) {
        let count = batch.len();
        for note in batch.into_iter().rev() { self.host.sub.rtc.notes.push_front(note); }
        for _ in 0..count {
            if !self.run_js_task(events, |cx| {
                let note = with_host(cx, |_, h| Ok(h.sub.rtc.notes.pop_front()))?;
                note.map_or(Ok(()), |n| deliver(cx, n))
            }) { break; }
        }
    }

    /// `MediaPermissionDecision`, `RevokeMediaCapture` and `MediaDevicesChanged`.
    pub(crate) fn rtc_command(&mut self, cmd: PageCommand, events: &mut Events) {
        if self.host.sub.rtc.classes.is_none() { return; }
        match cmd {
            PageCommand::MediaPermissionDecision { request_id, audio, video } => {
                let Some(g) = self.host.sub.rtc.prompts.get(&request_id).cloned() else { return };
                let host = self.config.media_device_host.clone();
                // The frame that asked may show another document by now.
                let live = self.host.frame_task_live(g.cap.owner());
                let e = engine(&mut self.host);
                let mut granted = true;
                for (asked, kind, scope) in [(g.audio.is_some(), MediaDeviceKind::AudioInput, audio), (g.video.is_some(), MediaDeviceKind::VideoInput, video)] {
                    // What is allowed once is for the document that asked, the rest for its origin.
                    if !asked || !live && scope == PermissionScope::AllowOnce { continue; }
                    e.privacy_mut().record_grant(&g.origin, kind, scope);
                    if let Some(host) = host.as_ref().filter(|_| scope != PermissionScope::AllowOnce) { host.set_origin_permission(&g.origin, kind, scope); }
                    granted &= scope.is_granted();
                }
                if !live {
                    self.host.sub.rtc.prompts.remove(&request_id);
                    return;
                }
                let Some(js) = self.js.as_mut() else { return };
                let res = js.with_context(Some(&mut self.host), |cx| crate::frames::with_frame(cx, Some(g.cap.owner().frame), |cx| with_host(cx, |vm, h| {
                    let r = if granted { open_capture(vm, h, &g.origin, g.video.clone(), g.audio.clone()) } else {
                        Err(RtcError::NotAllowedError("Permission denied".into()))
                    };
                    h.sub.rtc.prompts.remove(&request_id);
                    h.sub.rtc.notes.push_back(RtcNote::Settle(g.cap, r));
                    Ok(())
                })));
                if let Err(e) = res { self.report_error(e); }
            }
            PageCommand::RevokeMediaCapture { camera, mic } => {
                let host = self.config.media_device_host.clone();
                let r = &mut self.host.sub.rtc;
                // A screen is video, which is taken back with the camera.
                let revoked = |kind| if kind == MediaDeviceKind::AudioInput { mic } else { camera };
                // Late answers to an outstanding prompt cannot grant back a revoked device.
                let mut origins: HashSet<String> = r.capturing.extract_if(|(_, kind)| revoked(*kind)).map(|(origin, _)| origin).collect();
                for (_, g) in r.prompts.extract_if(|_, g| (camera && g.video.is_some()) || (mic && g.audio.is_some())) {
                    origins.insert(g.origin);
                    r.notes.push_back(RtcNote::Settle(g.cap, Err(RtcError::NotAllowedError("Permission revoked".into()))));
                }
                let mut hit: Vec<(u64, ObjId)> = r.tracks.iter().filter(|(_, t)| {
                    t.local && t.track.ready_state() == TrackReadyState::Live
                        && ((camera && t.track.kind() == TrackKind::Video) || (mic && t.track.kind() == TrackKind::Audio))
                }).map(|(&id, t)| (id, t.obj)).collect();
                hit.sort_unstable_by_key(|e| e.0);
                origins.insert(origin(&self.host));
                engine(&mut self.host).revoke_capture(camera, mic);
                for o in origins {
                    engine(&mut self.host).privacy_mut().revoke_origin(&o, camera, mic);
                    let Some(host) = &host else { continue };
                    if camera {
                        host.set_origin_permission(&o, MediaDeviceKind::VideoInput, PermissionScope::Denied);
                        host.set_origin_permission(&o, MediaDeviceKind::Display, PermissionScope::Denied);
                    }
                    if mic { host.set_origin_permission(&o, MediaDeviceKind::AudioInput, PermissionScope::Denied); }
                }
                let r = &mut self.host.sub.rtc;
                for (id, obj) in hit {
                    if let Some(t) = r.tracks.get_mut(&id) {
                        // A clone shares its source, so the engine's revoke ended it too.
                        if t.track.ready_state() == TrackReadyState::Live { t.track.revoke_source(); }
                        t.ended_seen = true;
                    }
                    r.notes.push_back(RtcNote::Fire(obj, "ended"));
                }
                r.capture_dirty = true;
            }
            PageCommand::MediaDevicesChanged => {
                let o = origin(&self.host);
                let tests = self.config.media_device_policy == MediaDevicePolicy::AllowAllForTests;
                let granted = self.host.sub.rtc.engine.as_ref().is_some_and(|e| e.privacy().has_any_grant(&o));
                if let (Some(d), true) = (self.host.sub.rtc.devices, granted || tests) {
                    self.host.sub.rtc.notes.push_back(RtcNote::Fire(d, "devicechange"));
                }
            }
            _ => return,
        }
        self.step_rtc(events);
    }
}

/// Installs the media-capture and WebRTC interfaces this realm may see.
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let window = h.config.worker_scope.is_none() && !h.config.skip_service_worker;
    // WebAudio's `createMediaStreamDestination()` needs `MediaStream` wherever WebAudio installs.
    #[cfg(feature = "audio")]
    let audio = h.config.web_audio_policy != makepad_web_types::WebAudioPolicy::Disabled;
    #[cfg(not(feature = "audio"))]
    let audio = false;
    if !window && !audio { return; }
    rtc(h).classes = Some(RtcClasses::register(vm));
    crate::media_devices_js::install_streams(vm, h);
    if !window { return; }
    crate::media_devices_js::install(vm, h);
    crate::rtc_peer_js::install(vm, h);
}
