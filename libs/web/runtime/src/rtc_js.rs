//! WebRTC and media-capture host state behind `navigator.mediaDevices`, `MediaStream`,
//! `MediaStreamTrack` (`media_devices_js.rs`), `RTCPeerConnection` (`rtc_peer_js.rs`) and
//! `RTCDataChannel` (`rtc_dc_js.rs`), over one per-document `makepad_web_rtc::RtcEngine`.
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
//! Cost on the UI thread: each turn drains every open peer connection's event queue (a mutex and
//! a channel drain each) and checks live local tracks for an end; nothing blocks. Transport and
//! media work run on the engine's own threads.

use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_js::Capability;
use crate::js_host::{field, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use crate::RuntimeEvent;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId, ObjectKind};
use makepad_web_rtc::{
    DataChannelId, DataChannelState, MediaStreamTrack, RtcEngine, RtcError, RtcEvent, TrackId, TrackKind,
    TrackReadyState,
};
use makepad_web_types::rtc::{
    ActiveCaptureState, AudioCaptureParams, MediaDeviceKind, MediaDevicePolicy, PermissionScope, VideoCaptureParams,
};
use makepad_web_types::PageCommand;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

/// How often a turn comes while a peer connection is open or a capture is live.
const LIVE_TICK: Duration = Duration::from_millis(8);

#[derive(Clone, Copy)]
pub(crate) struct RtcClasses {
    pub token: HostClassId,
    pub desc: HostClassId,
    pub cand: HostClassId,
    pub transceiver: HostClassId,
    pub sender: HostClassId,
    pub receiver: HostClassId,
    pub stats: HostClassId,
    pub device: HostClassId,
}

impl RtcClasses {
    fn all(self) -> [HostClassId; 8] {
        [self.token, self.desc, self.cand, self.transceiver, self.sender, self.receiver, self.stats, self.device]
    }
}

/// Which wrapper a collected token stood for.
#[derive(Clone, Copy)]
pub(crate) enum Owner { Devices, Stream(u64), Track(u64), Peer(u64), Channel(u64) }

pub(crate) struct StreamRec { pub obj: ObjId, pub id: String, pub tracks: Vec<u64> }

pub(crate) struct TrackRec {
    pub obj: ObjId,
    pub track: Arc<MediaStreamTrack>,
    /// A camera or microphone capture (or a clone of one), as opposed to a remote track.
    pub local: bool,
    /// Its `ended` event was fired, or script stopped it (which fires none).
    pub ended_seen: bool,
}

pub(crate) struct PeerRec {
    pub obj: ObjId,
    /// The engine's id for the connection.
    pub pc: u64,
    pub closed: bool,
    pub channels: HashMap<DataChannelId, u64>,
    /// Remote `MediaStream` wrappers by their SDP stream id.
    pub remote_streams: HashMap<String, u64>,
}

pub(crate) struct ChannelRec {
    pub obj: ObjId,
    pub peer: u64,
    pub dc: DataChannelId,
    pub label: String,
    pub protocol: String,
    pub ordered: bool,
    pub max_life: Option<u16>,
    pub max_retransmits: Option<u16>,
    pub negotiated: bool,
    pub stream_id: Option<u16>,
    pub state: DataChannelState,
    pub binary_blob: bool,
    pub low_threshold: usize,
}

/// A `getUserMedia` call waiting for the user's answer.
#[derive(Clone)]
pub(crate) struct PendingGum { pub cap: Capability, pub video: Option<VideoCaptureParams>, pub audio: Option<AudioCaptureParams> }

/// What the next turn delivers to script.
pub(crate) enum RtcNote {
    Fire(ObjId, &'static str),
    Settle(Capability, Result<JsValue, (&'static str, String)>),
    Peer(u64, RtcEvent),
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
    pub notes: VecDeque<RtcNote>,
    pub prompts: HashMap<u64, PendingGum>,
    pub next_request: u64,
    pub last_capture: ActiveCaptureState,
    /// A capture may have changed (opened or stopped by script): sync on the next turn.
    pub capture_dirty: bool,
}

pub(crate) fn rtc(h: &mut WebHost) -> &mut RtcHostState { &mut h.sub.rtc }

pub(crate) fn origin(h: &WebHost) -> String { h.page.origin.to_string() }

/// This document's engine, made on first use.
pub(crate) fn engine(h: &mut WebHost) -> &mut RtcEngine {
    if h.sub.rtc.engine.is_none() {
        let e = RtcEngine::new(origin(h), h.config.rtc_config.clone(), h.config.media_device_policy, h.config.media_device_host.clone());
        h.sub.rtc.engine = Some(e);
    }
    h.sub.rtc.engine.as_mut().expect("engine made above")
}

/// A `DOMException` name and message for an engine error.
pub(crate) fn err_pair(e: RtcError) -> (&'static str, String) { (e.dom_name(), e.to_string()) }

pub(crate) fn rtc_err(vm: &mut Vm, h: &WebHost, e: RtcError) -> makepad_js::error::JsException {
    h.dom_exception(vm, e.dom_name(), &e.to_string())
}

/// Copies the host's persisted per-origin grants into the engine's ledger; returns the kinds
/// the host remembers as denied.
pub(crate) fn mirror_cached_grants(h: &mut WebHost) -> Vec<MediaDeviceKind> {
    let Some(host) = h.config.media_device_host.clone() else { return Vec::new() };
    let o = origin(h);
    let mut denied = Vec::new();
    for kind in [MediaDeviceKind::AudioInput, MediaDeviceKind::VideoInput] {
        match host.cached_permission(&o, kind) {
            Some(PermissionScope::AllowOrigin) if !engine(h).privacy().has_grant(&o, kind) => {
                engine(h).privacy_mut().record_grant(&o, kind, PermissionScope::AllowOrigin);
            }
            Some(PermissionScope::Denied) => denied.push(kind),
            _ => {}
        }
    }
    denied
}

/// A token whose collection tells the host that `owner`'s wrapper is gone.
pub(crate) fn new_token(vm: &mut Vm, h: &mut WebHost, owner: Owner) -> JsValue {
    let id = h.fresh_id();
    let r = rtc(h);
    r.tokens.insert(id, owner);
    let class_id = r.classes.expect("rtc installed").token;
    JsValue::from_obj(vm.alloc_object(None, ObjectKind::Host { class_id, data_id: id, internal: vec![] }))
}

/// An `EventTarget` wrapper with prototype `proto` and slots `[token, extra]`.
pub(crate) fn new_target(vm: &mut Vm, h: &mut WebHost, proto: ObjId, owner: impl FnOnce(u64) -> Owner, extra: JsValue) -> (u64, ObjId) {
    let tid = h.fresh_id();
    vm.temp_roots.push(extra);
    let token = new_token(vm, h, owner(tid));
    vm.temp_roots.push(token);
    h.host_event_targets.insert(tid, Vec::new());
    let obj = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, tid, vec![token, extra]);
    vm.temp_roots.pop();
    vm.temp_roots.pop();
    (tid, obj.as_obj().expect("object"))
}

/// Sets a wrapper's `extra` slot.
pub(crate) fn set_extra(vm: &mut Vm, obj: ObjId, v: JsValue) {
    if let ObjectKind::Host { internal, .. } = &mut vm.heap.obj_mut(obj).kind {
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
    JsValue::from_obj(vm.alloc_object(Some(h.protos[proto]), ObjectKind::Host { class_id, data_id, internal }))
}

/// A promise settled on the next turn with what `f` gives.
pub(crate) fn promise_note(cx: &mut JsContext, f: impl FnOnce(&mut Vm, &mut WebHost) -> Result<JsValue, (&'static str, String)>) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    with_host(cx, |vm, h| {
        let r = f(vm, h);
        h.sub.rtc.notes.push_back(RtcNote::Settle(cap, r));
        Ok(JsValue::from_obj(cap.promise()))
    })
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

/// Fires `kind` (an `Event` of interface `class`) at `target`, with `fields` set on the event.
pub(crate) fn fire(cx: &mut JsContext, target: ObjId, kind: &str, class: &str, fields: &[(&str, JsValue)]) -> JsResult<()> {
    let mark = cx.root_mark();
    cx.root(JsValue::from_obj(target));
    for (_, v) in fields { cx.root(*v); }
    let ev = with_host(cx, |vm, h| Ok(h.new_event(vm, class, LiveEvent::new(kind, false, false, JsValue::UNDEFINED)).1))?;
    cx.root(ev);
    if let Some(o) = ev.as_obj() {
        for (k, v) in fields { field(cx.vm, o, k, *v); }
    }
    let r = dispatch(cx, JsValue::from_obj(target), ev).map(|_| ());
    cx.root_reset(mark);
    r
}

impl RtcHostState {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        self.classes.is_some_and(|c| c.all().contains(&class))
    }

    /// Roots what must outlive script references: `navigator.mediaDevices`, open peer
    /// connections, open data channels, live tracks, pending prompts and queued notes.
    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        if let Some(o) = self.devices { tr.mark_obj(o); }
        for p in self.peers.values().filter(|p| !p.closed) { tr.mark_obj(p.obj); }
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
                RtcNote::Peer(..) => {}
            }
        }
    }

    /// Every JS value an RTC host object holds is in its VM-traced slots.
    pub(crate) fn trace_object(&mut self, _class: HostClassId, _id: u64, _tr: &mut GcTracer<'_>) {}

    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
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

    pub(crate) fn has_pending_work(&self) -> bool { !self.notes.is_empty() || self.capture_dirty }

    pub(crate) fn next_wakeup(&self) -> Option<Duration> {
        if self.has_pending_work() { return Some(Duration::ZERO); }
        let live_pc = self.peers.values().any(|p| !p.closed);
        let live_capture = self.last_capture.camera_active || self.last_capture.mic_active;
        (live_pc || live_capture).then_some(LIVE_TICK)
    }

    /// Queues every open peer connection's engine events.
    fn poll_peers(&mut self) {
        let Some(engine) = self.engine.as_mut() else { return };
        let mut open: Vec<(u64, u64)> = self.peers.iter().filter(|(_, p)| !p.closed).map(|(&t, p)| (t, p.pc)).collect();
        open.sort_unstable();
        for (tid, pc) in open {
            let Some(p) = engine.peer_mut(pc) else { continue };
            for ev in p.poll_events() { self.notes.push_back(RtcNote::Peer(tid, ev)); }
        }
    }

    /// Queues `ended` for tracks whose source stopped without script asking (revoke, a remote end).
    fn poll_tracks(&mut self) {
        let mut ended: Vec<(u64, ObjId)> = self.tracks.iter()
            .filter(|(_, t)| !t.ended_seen && t.track.ready_state() == TrackReadyState::Ended)
            .map(|(&id, t)| (id, t.obj)).collect();
        ended.sort_unstable_by_key(|e| e.0);
        for (id, obj) in ended {
            if let Some(t) = self.tracks.get_mut(&id) { t.ended_seen = true; }
            self.notes.push_back(RtcNote::Fire(obj, "ended"));
        }
    }
}

fn deliver(cx: &mut JsContext, note: RtcNote) -> JsResult<()> {
    match note {
        RtcNote::Fire(obj, kind) => fire(cx, obj, kind, "Event", &[]),
        RtcNote::Settle(cap, res) => {
            let mark = cx.root_mark();
            cap.root(cx);
            let v = match res {
                Ok(v) => Ok(cx.root(v)),
                Err((name, msg)) => Err(with_host(cx, |vm, h| Ok(h.dom_exception(vm, name, &msg)))?),
            };
            let r = cap.settle(cx, v).map(|_| ());
            cx.root_reset(mark);
            r
        }
        RtcNote::Peer(tid, ev) => crate::rtc_peer_js::deliver_peer_event(cx, tid, ev),
    }
}

/// Opens the camera and/or microphone (the grant is already checked) and wraps the stream.
pub(crate) fn open_capture(vm: &mut Vm, h: &mut WebHost, video: Option<VideoCaptureParams>, audio: Option<AudioCaptureParams>) -> Result<JsValue, (&'static str, String)> {
    let wake: crate::WakeFn = h.config.wake.clone().unwrap_or_else(|| Arc::new(|| {}));
    let stream = engine(h).open_local_capture(video, audio, wake).map_err(err_pair)?;
    h.sub.rtc.capture_dirty = true;
    let tracks = stream.tracks().to_vec();
    Ok(crate::media_devices_js::wrap_stream(vm, h, stream.id().to_string(), tracks, true))
}

impl PageSession {
    /// One turn of WebRTC: peer connection events, ended tracks, then the events, promises and
    /// callbacks they produce, and the tab's capture state.
    pub(crate) fn step_rtc(&mut self, events: &mut Events) {
        let r = &mut self.host.sub.rtc;
        if r.classes.is_none() { return; }
        r.poll_peers();
        r.poll_tracks();
        // Notes queued while this batch runs wait for the next turn; queued ones stay rooted.
        let count = r.notes.len();
        if count > 0 {
            self.set_fuel(self.config.turn_ops_budget);
            if let Some(js) = self.js.as_mut() {
                let res = js.with_context(Some(&mut self.host), |cx| {
                    for _ in 0..count {
                        let Some(n) = with_host(cx, |_, h| Ok(h.sub.rtc.notes.pop_front()))? else { break };
                        deliver(cx, n)?;
                    }
                    Ok(())
                });
                self.record_ops();
                if let Err(e) = res { self.report_error(e); }
                self.microtasks(events);
            }
        }
        if let Some(ev) = sync_capture(&mut self.host) { events.push(ev); }
    }

    /// `MediaPermissionDecision`, `RevokeMediaCapture` and `MediaDevicesChanged`.
    pub(crate) fn rtc_command(&mut self, cmd: PageCommand, events: &mut Events) {
        if self.host.sub.rtc.classes.is_none() { return; }
        match cmd {
            PageCommand::MediaPermissionDecision { request_id, audio, video } => {
                let Some(g) = self.host.sub.rtc.prompts.get(&request_id).cloned() else { return };
                let o = origin(&self.host);
                let e = engine(&mut self.host);
                let mut granted = true;
                for (asked, kind, scope) in [(g.audio.is_some(), MediaDeviceKind::AudioInput, audio), (g.video.is_some(), MediaDeviceKind::VideoInput, video)] {
                    if !asked { continue; }
                    e.grant_permission(kind, scope);
                    granted &= scope.is_granted() && e.privacy().has_grant(&o, kind);
                }
                let Some(js) = self.js.as_mut() else { return };
                let res = js.with_context(Some(&mut self.host), |cx| with_host(cx, |vm, h| {
                    let r = if granted { open_capture(vm, h, g.video.clone(), g.audio.clone()) } else {
                        Err(("NotAllowedError", "Permission denied".to_string()))
                    };
                    h.sub.rtc.prompts.remove(&request_id);
                    h.sub.rtc.notes.push_back(RtcNote::Settle(g.cap, r));
                    Ok(())
                }));
                if let Err(e) = res { self.report_error(e); }
            }
            PageCommand::RevokeMediaCapture { camera, mic } => {
                let host = self.config.media_device_host.clone();
                let o = origin(&self.host);
                let r = &mut self.host.sub.rtc;
                let mut hit: Vec<(u64, ObjId)> = r.tracks.iter().filter(|(_, t)| {
                    t.local && t.track.ready_state() == TrackReadyState::Live
                        && ((camera && t.track.kind() == TrackKind::Video) || (mic && t.track.kind() == TrackKind::Audio))
                }).map(|(&id, t)| (id, t.obj)).collect();
                hit.sort_unstable_by_key(|e| e.0);
                engine(&mut self.host).revoke_capture(camera, mic);
                if let Some(host) = host {
                    if camera { host.set_origin_permission(&o, MediaDeviceKind::VideoInput, PermissionScope::Denied); }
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
    let reg = |vm: &mut Vm, n| WebHost::register_dynamic_class(vm, n);
    rtc(h).classes = Some(RtcClasses {
        token: reg(vm, "RtcWrapperToken"), desc: reg(vm, "RTCSessionDescription"), cand: reg(vm, "RTCIceCandidate"),
        transceiver: reg(vm, "RTCRtpTransceiver"), sender: reg(vm, "RTCRtpSender"), receiver: reg(vm, "RTCRtpReceiver"),
        stats: reg(vm, "RTCStatsReport"), device: reg(vm, "MediaDeviceInfo"),
    });
    crate::media_devices_js::install_streams(vm, h);
    if !window { return; }
    crate::media_devices_js::install(vm, h);
    crate::rtc_peer_js::install(vm, h);
}
