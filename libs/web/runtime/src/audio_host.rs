//! WebAudio host state behind `AudioContext` / `OfflineAudioContext` (`audio_js.rs`), the nodes
//! (`audio_nodes_js.rs`) and `AudioParam` (`audio_param_js.rs`): the per-document contexts and
//! their engines, GC rooting and finalization, the decode worker, tab mute, autoplay gating and the
//! `MediaElementAudioSourceNode` tap.
//!
//! Cost on the UI thread: a JS call queues one bounded command for the audio thread (a realtime
//! context) or edits the offline graph in place. Each turn drains finished decodes and engine
//! events, and steps each rendering `OfflineAudioContext` by at most [`OFFLINE_QUANTA_PER_TURN`]
//! quanta (about 11 s of 48 kHz audio). A realtime context renders on the host's audio thread; one
//! with no host output keeps its renderer here and only drains its commands, rendering nothing.

use crate::audio_js::worklet::ProcessorFault;
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_js::Capability;
use crate::js_host::{with_host, HostClass, WebHost};
pub(crate) use crate::js_host::{set_slot, slot, slot_attributes};
use crate::session::{Events, PageSession};
use makepad_js::error::{JsException, JsResult};
use makepad_web_audio::nodes_source::AudioBufferHost;
use makepad_web_audio::script_processor::{ScriptBlock, ScriptIo};
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId};
use makepad_web_audio::{
    decode_audio_data, AnalyserState, AudioBufferData, AudioContextController, AudioContextState, AudioError,
    AudioGraph, AudioSampleRing, ChannelCountMode, ChannelInterpretation, ContextTelemetry, EdgeTarget, GraphCommand, GraphEdge, GraphEvent,
    IirFilterState, NodeId, NodeSpec, OfflineRenderEngine, OfflineStepResult, PlaybackStats, RealtimeAudioRenderer,
};
use crate::tree_build::layout_id;
use makepad_web_css::{Display, Visibility};
use makepad_web_dom::NodeId as DomNode;
use makepad_web_types::media::{AudioOutputHandle, AudioRenderSource, MediaAudioTap, MediaDecodeBackend};
use makepad_web_types::{AudioAutoplayPolicy, WebAudioPolicy};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Weak};

/// Render quanta an `OfflineAudioContext` advances per turn.
pub(crate) const OFFLINE_QUANTA_PER_TURN: usize = 4_096;
/// Frames of the ring between a tapped media element and its source node (~680 ms at 48 kHz).
const TAP_RING_FRAMES: usize = 32_768;

crate::js_host::class_group!(pub(crate) Classes {
    token: "AudioWrapperToken", param: "AudioParam", buffer: "AudioBuffer",
    wave: "PeriodicWave", listener: "AudioListener", stats: "AudioPlaybackStats",
});

/// Which wrapper a collected token stood for.
#[derive(Clone, Copy)]
pub(crate) enum Owner { Ctx(u64), Node(u64), Stream(u64), Track(u64) }

pub(crate) enum Engine {
    /// Only the clock and stats outlive close. A `{type: "none"}` sink runs the graph silently.
    Live { ctrl: Arc<ContextTelemetry>, io: Option<Box<LiveIo>>, no_output: Arc<AtomicBool> },
    /// `renders` holds one promise per queued chunk, oldest first; a `whole` one is the plain
    /// `startRendering()` of the full length, which also fires `complete`.
    Offline { eng: OfflineRenderEngine, renders: VecDeque<Render>, suspends: Vec<(u64, Capability)> },
}

/// The control thread owns both endpoints when the host has no output for this context.
pub(crate) struct LiveIo {
    pub control: AudioContextController,
    out: Option<AudioOutputHandle>,
    local: Option<RealtimeAudioRenderer>,
    /// Cleanup and playback policy changes must survive a full command ring. Keep order until
    /// accepted, including the disconnects that must precede reuse of a node slot.
    pending: VecDeque<Deferred>,
    sent: u64,
    drained: u64,
}

#[derive(Clone, Copy)]
enum Deferred { Disconnect(GraphEdge), Remove(NodeId), Running(bool) }

impl LiveIo {
    fn new(control: AudioContextController, out: Option<AudioOutputHandle>, local: Option<RealtimeAudioRenderer>,
        no_output: Arc<AtomicBool>) -> Engine {
        let ctrl = control.telemetry().clone();
        let io = Self { control, out, local, pending: VecDeque::new(), sent: 0, drained: 0 };
        Engine::Live { ctrl, io: Some(Box::new(io)), no_output }
    }

    fn accepted(&mut self) {
        self.sent += 1;
        if self.local.is_some() { self.drain(); }
    }

    fn drain(&mut self) {
        if self.sent != self.drained {
            if let Some(renderer) = &mut self.local { renderer.render_add(48_000, 0, &mut [], &mut []); }
        }
        // Read first so a racing callback can only cause an extra turn, never a missed return.
        self.drained = self.control.telemetry().commands_applied();
        self.control.drain_retired();
    }

    fn flush_pending(&mut self) -> Result<(), AudioError> {
        while let Some(&next) = self.pending.front() {
            match next {
                Deferred::Disconnect(edge) => self.control.disconnect(edge)?,
                Deferred::Remove(id) => self.control.remove_node(id)?,
                Deferred::Running(running) => self.control.set_running(running)?,
            }
            self.pending.pop_front();
            self.accepted();
        }
        Ok(())
    }

    fn defer(&mut self, next: Deferred) {
        self.pending.push_back(next);
        if self.pending.len() == 1 && self.flush_pending().is_err() {
            eprintln!("WebAudio command queue full, retaining control changes for the next turn");
        }
    }

    pub fn set_running(&mut self, running: bool) {
        self.defer(Deferred::Running(running));
    }

    pub fn issue<T>(&mut self, send: impl FnOnce(&mut AudioContextController) -> Result<T, AudioError>) -> Result<T, AudioError> {
        self.flush_pending()?;
        let value = send(&mut self.control)?;
        self.accepted();
        Ok(value)
    }
}

impl Drop for LiveIo {
    fn drop(&mut self) {
        let _ = self.control.close();
        if let Some(mut out) = self.out.take() { out.close(); }
        self.local = None;
        self.control.drain_retired();
    }
}

pub(crate) struct Render {
    pub cap: Capability,
    pub whole: bool,
    /// End frame of the reservation, including all earlier queued chunks.
    pub end: usize,
    pub bytes: usize,
}

/// A `ScriptProcessorNode`'s host end, keyed by its node record.
pub(crate) struct ScriptRec { pub ctx: u64, pub obj: ObjId, pub io: ScriptIo, pub size: usize }

pub(crate) struct Ctx {
    pub obj: ObjId,
    pub engine: Engine,
    pub sample_rate: f32,
    pub state: AudioContextState,
    /// Suspended by script (`suspend()`), so a user gesture does not start it.
    pub user_suspended: bool,
    /// Held silent while its frame is out of sight and the frame's `media-playback-while-not-visible`
    /// policy forbids playing there; showing the frame resumes it.
    pub interrupted: bool,
    pub resumes: Vec<Capability>,
    pub nodes: HashMap<NodeId, u64>,
    /// The document whose script made it: its origin and base URL (a frame's, not the page's).
    /// The context closes once this document stops being fully active.
    pub doc: DomNode,
    /// Frames in its render quantum (`renderQuantumSize`).
    pub quantum: usize,
    /// How far its realm's time origin is after the page's, in milliseconds.
    pub time_offset: f64,
}

/// Node-specific state mirrored on the JS side.
#[derive(Default)]
pub(crate) struct Mirror {
    pub osc_type: makepad_web_audio::OscillatorType,
    pub filter: makepad_web_audio::BiquadFilterType,
    pub panner: makepad_web_audio::PannerConfig,
    pub looping: (bool, f64, f64),
    pub oversample: makepad_web_audio::OverSampleType,
    pub normalize: bool,
    pub iir: Option<Box<IirFilterState>>,
    pub analyser: Option<Box<AnalyserState>>,
    pub element: Option<DomNode>,
    /// An `AudioBufferSourceNode` took a non-null buffer once: a later non-null one is refused
    /// even after `.buffer = null`.
    pub buffer_set: bool,
}

pub(crate) struct NodeRec {
    pub ctx: u64,
    pub id: NodeId,
    pub kind: crate::audio_nodes_js::Kind,
    pub obj: ObjId,
    pub edges: Vec<GraphEdge>,
    /// Its `AudioParam`s' ids, in the engine's parameter order.
    pub params: Vec<u64>,
    pub started: bool,
    pub ended: bool,
    /// Context time a started non-looping buffer source runs out, and a `stop(when)` time:
    /// the page wakes then to take the `ended` event though nothing else is due.
    pub ends_at: Option<f64>,
    pub stop_at: Option<f64>,
    pub channels: (usize, ChannelCountMode, ChannelInterpretation),
    pub io: (u8, u8),
    pub worklet_instance: Option<u64>,
    pub m: Mirror,
}

/// The graph shares the planar allocation until script asks for mutable samples again.
pub(crate) struct BufRec {
    pub sample_rate: f32,
    pub data: Arc<AudioBufferData>,
    pub views: Vec<Option<ObjId>>,
}

pub(crate) struct StreamRec { pub tracks: Vec<u64>, pub id: String }
pub(crate) struct TrackRec {
    pub obj: ObjId,
    /// The audio the track carries; its clones share it.
    pub ring: Arc<AudioSampleRing>,
    pub enabled: Arc<AtomicBool>,
    pub muted: Arc<AtomicBool>,
    pub ended: Arc<AtomicBool>,
    pub id: String,
}

/// What the next turn delivers to script.
pub(crate) enum Note {
    Decoded(u64, Result<AudioBufferData, AudioError>),
    Event(ObjId, &'static str),
    Settle(Capability, Result<(), (&'static str, String)>),
    Complete(u64, Capability, AudioBufferData),
    /// One chunk of an incrementally rendered offline context; the last one closes it.
    Chunk(u64, Capability, AudioBufferData, bool),
    /// A `ScriptProcessorNode` filled a block: `audioprocess` at it.
    AudioProcess(ObjId, u64, Box<ScriptBlock>),
    /// A `setSinkId()` switches the context's output and settles its promise.
    Sink(ObjId, u64, Capability, crate::audio_js::Sink),
    /// A realtime context allowed to start runs: "running" and its `statechange` (W3C: a task
    /// after the constructor), unless script suspended or closed it first.
    Started(ObjId, u64),
    /// An offline context finished rendering: its `statechange` to "closed", the task after
    /// `complete` (which already reads "closed": the promise's continuation sees it).
    Closed(ObjId, u64),
    /// An `AudioWorkletNode`'s processor errored: `processorerror` at the node.
    Fault(ObjId, ProcessorFault),
}

pub(crate) struct Decode { pub cap: Capability, pub ok: Option<ObjId>, pub err: Option<ObjId> }

struct DecodeJob { id: u64, bytes: Vec<u8>, sample_rate: f32 }

struct DecodeWorker {
    tx: SyncSender<(DecodeJob, usize)>,
    rx: Receiver<Result<AudioBufferData, AudioError>>,
    ready: Arc<AtomicBool>,
    active: Option<(u64, usize)>,
    queued: VecDeque<DecodeJob>,
    input_bytes: usize,
}

/// The platform supplies the implementation, the page's backend grants the codec. Consult
/// capabilities on the worker only for AAC: the first probe can open platform decoders.
struct PageAac<'a> { backend: Option<&'a dyn MediaDecodeBackend>, max: usize }

impl makepad_web_audio::AacPacketDecoder for PageAac<'_> {
    fn decode_aac(&self, rate: u32, channels: u8, config: &[u8], packets: &[&[u8]])
        -> Result<(u32, u8, Vec<f32>), AudioError> {
        let host = AudioBufferHost::get().filter(|_| self.backend.is_some_and(|b| b.capabilities().aac))
            .ok_or_else(|| AudioError::Encoding("AAC decoder not available on this platform".into()))?;
        (host.aac_decoder)(self.max).decode_aac(rate, channels, config, packets)
    }
}

impl DecodeWorker {
    fn start(config: &crate::RuntimeConfig) -> std::io::Result<Self> {
        // Only one result can be in flight. Its delivery updates the page's PCM budget before
        // the next job gets its limit, even when script submits many buffers in one turn.
        let (tx, jobs) = sync_channel::<(DecodeJob, usize)>(1);
        let (done, rx) = sync_channel(1);
        let ready = Arc::new(AtomicBool::new(false));
        let flag = ready.clone();
        let (backend, wake) = (config.media_backend.clone(), config.wake.clone());
        std::thread::Builder::new().name("makepad-web-audio-decode".into()).spawn(move || {
            for (job, max) in jobs {
                let aac = PageAac { backend: backend.as_deref(), max };
                let result = decode_audio_data(&job.bytes, job.sample_rate, max, Some(&aac));
                drop(job);
                if done.send(result).is_err() { break; }
                flag.store(true, Ordering::Release);
                if let Some(w) = &wake { w(); }
            }
        })?;
        Ok(Self { tx, rx, ready, active: None, queued: VecDeque::new(), input_bytes: 0 })
    }
}

/// Keep room for compressed input, interleaved PCM, planar channels, resampling, script
/// views and other tabs. Headless embedders can supply a heap policy without platform APIs.
pub(crate) fn buffer_limit(config: &crate::RuntimeConfig) -> usize {
    let configured = config.audio_limits.max_decoded_buffer_bytes;
    if configured != makepad_web_audio::AudioLimits::default().max_decoded_buffer_bytes {
        return configured;
    }
    let bytes = config.media_backend.as_ref().and_then(|_| AudioBufferHost::get()).and_then(|host| host.physical_memory_bytes)
        .map_or(config.max_js_heap_bytes / 4, |ram| usize::try_from(ram / 16).unwrap_or(usize::MAX));
    bytes.min(isize::MAX as usize)
}

#[derive(Default)]
pub(crate) struct WebAudioHost {
    pub classes: Option<Classes>,
    pub tokens: HashMap<u64, Owner>,
    pub ctxs: HashMap<u64, Ctx>,
    pub nodes: HashMap<u64, NodeRec>,
    pub scripts: HashMap<u64, ScriptRec>,
    pub params: HashMap<u64, crate::audio_param_js::ParamRec>,
    pub bufs: HashMap<u64, BufRec>,
    pub waves: HashMap<u64, Arc<makepad_web_audio::PeriodicWaveData>>,
    pub streams: HashMap<u64, StreamRec>,
    pub tracks: HashMap<u64, TrackRec>,
    pub notes: VecDeque<Note>,
    /// Processor faults the worklet realms report, and the (context, node) each instance plays in.
    pub faults: Arc<std::sync::Mutex<Vec<ProcessorFault>>>,
    pub worklet_nodes: HashMap<u64, (u64, NodeId)>,
    pub decodes: HashMap<u64, Decode>,
    decoder: Option<DecodeWorker>,
    pub gesture: bool,
    pub muted: bool,
    /// Each context's `AudioPlaybackStats` as first read this turn.
    pub stats: HashMap<u64, PlaybackStats>,
    pub buffer_bytes: usize,
    /// Snapshots retained by the graph after a write or JS collection. Weak references
    /// let the control thread reclaim the charge after the engine returns the last owner.
    pub snapshots: Vec<(Weak<AudioBufferData>, usize)>,
    pub captured: HashSet<DomNode>,
}

/// The engine's renderer as the host's output slot sees it.
struct LiveRender { renderer: RealtimeAudioRenderer, no_output: Arc<AtomicBool> }
impl AudioRenderSource for LiveRender {
    fn render_add(&mut self, rate: u32, t: u64, l: &mut [f32], r: &mut [f32]) -> bool {
        if !self.no_output.load(Ordering::Acquire) { return self.renderer.render_add(rate, t, l, r); }
        let frames = l.len().min(r.len());
        let mut done = 0;
        loop {
            let (mut left, mut right) = ([0.0f32; 512], [0.0f32; 512]);
            let n = (frames - done).min(left.len());
            let at = t + done as u64 * 1_000_000_000 / u64::from(rate.max(1));
            if !self.renderer.render_add(rate, at, &mut left[..n], &mut right[..n]) { return false; }
            done += n;
            if done >= frames { return true; }
        }
    }
}

/// Carries a media element's voice into its `MediaElementAudioSourceNode` ring.
struct RingTap(Arc<AudioSampleRing>);
impl MediaAudioTap for RingTap {
    fn push_48k_stereo(&self, left: &[f32], right: &[f32]) { self.0.push_planar_stereo(left, right); }
}

pub(crate) fn audio(h: &mut WebHost) -> &mut WebAudioHost { &mut h.sub.audio }

/// The JS exception for an engine error (`RangeError`, `TypeError`, or the matching `DOMException`).
pub(crate) fn audio_err(vm: &mut Vm, h: &WebHost, e: AudioError) -> JsException {
    match &e {
        AudioError::Range(m) => vm.range_error(m),
        AudioError::Type(m) => vm.type_error(m),
        _ => h.dom_exception(vm, e.dom_name(), &e.to_string()),
    }
}

pub(crate) fn engine_policy(p: WebAudioPolicy) -> makepad_web_audio::WebAudioPolicy {
    match p {
        WebAudioPolicy::Disabled => makepad_web_audio::WebAudioPolicy::Disabled,
        WebAudioPolicy::PromptPerOrigin => makepad_web_audio::WebAudioPolicy::PromptPerOrigin,
        WebAudioPolicy::AllowAll => makepad_web_audio::WebAudioPolicy::AllowAll,
    }
}

/// Whether the calling document (a frame's own, else the page) may make audio: the policy, and
/// under `PromptPerOrigin` its origin's grant. A refusal is noted for the host with that origin
/// (`RuntimeEvent::WebAudioBlocked`).
pub(crate) fn origin_allowed(vm: &Vm, h: &mut WebHost) -> bool {
    let doc = crate::frames_nav::caller_doc(vm, h).unwrap_or(h.page.doc);
    let origin = h.document_origin(doc).to_string();
    let c = &h.config;
    let allowed = c.web_audio_policy == WebAudioPolicy::AllowAll
        || c.web_audio_permissions.as_ref().is_some_and(|p| p.is_allowed(c.web_audio_policy, &origin));
    if !allowed { h.sub.audio_signals.note_blocked(origin); }
    allowed
}

/// A token whose collection tells the host that `owner`'s wrapper is gone.
pub(crate) fn new_token(vm: &mut Vm, h: &mut WebHost, owner: Owner) -> JsValue {
    let id = h.fresh_id();
    let a = audio(h);
    a.tokens.insert(id, owner);
    let class_id = a.classes.expect("audio installed").token;
    JsValue::from_obj(vm.alloc_host_object(None, class_id, id, vec![]))
}

/// An `EventTarget` wrapper with prototype `proto`, slots `[token, extra]`.
pub(crate) fn new_target(vm: &mut Vm, h: &mut WebHost, proto: ObjId, owner: impl FnOnce(u64) -> Owner) -> (u64, ObjId) {
    let tid = h.fresh_id();
    let token = new_token(vm, h, owner(tid));
    vm.temp_roots.push(token);
    h.host_event_targets.insert(tid, Vec::new());
    let obj = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, tid, vec![token, JsValue::UNDEFINED]);
    vm.temp_roots.pop();
    (tid, obj.as_obj().expect("object"))
}

/// Sets a wrapper's `extra` slot (the node's buffer, curve, element or stream).
pub(crate) fn set_extra(vm: &mut Vm, obj: ObjId, v: JsValue) {
    if let Some(internal) = vm.host_internal_mut(obj) {
        if internal.len() > 1 { internal[1] = v; }
    }
}

pub(crate) fn extra(vm: &Vm, obj: ObjId) -> JsValue { crate::js_host::internal(vm, JsValue::from_obj(obj), 1) }

pub(crate) fn ctx_id(vm: &Vm, h: &WebHost, this: JsValue) -> Option<u64> {
    h.try_id(vm, this, HostClass::EventTargetObj).filter(|id| h.sub.audio.ctxs.contains_key(id))
}

pub(crate) fn node_id(vm: &Vm, h: &WebHost, this: JsValue) -> Option<u64> {
    h.try_id(vm, this, HostClass::EventTargetObj).filter(|id| h.sub.audio.nodes.contains_key(id))
}

impl Ctx {
    pub fn closed(&self) -> bool { self.state == AudioContextState::Closed }
    /// What `AudioContext.state` reads in script.
    pub fn state_str(&self) -> &'static str { if self.interrupted { "interrupted" } else { self.state.as_str() } }
    pub fn is_offline(&self) -> bool { matches!(self.engine, Engine::Offline { .. }) }

    pub fn current_time(&self) -> f64 {
        match &self.engine {
            Engine::Live { ctrl, .. } => ctrl.current_time(),
            Engine::Offline { eng, .. } => eng.current_time(),
        }
    }

    /// One command to the graph: queued for the audio thread, or applied to the offline graph.
    pub fn send(&mut self, cmd: GraphCommand) -> Result<(), AudioError> {
        match &mut self.engine {
            Engine::Live { io: Some(io), .. } => io.issue(|ctrl| ctrl.send(cmd)),
            Engine::Live { io: None, .. } => Ok(()),
            Engine::Offline { eng, .. } => { eng.apply_command(cmd); Ok(()) }
        }
    }

    pub fn create_node(&mut self, spec: NodeSpec) -> Result<NodeId, AudioError> {
        match &mut self.engine {
            Engine::Live { io: Some(io), .. } => io.issue(|ctrl| ctrl.create_node(spec)),
            Engine::Live { io: None, .. } => Err(AudioError::InvalidState("AudioContext is closed".into())),
            Engine::Offline { eng, .. } => eng.graph_mut().add_node(spec),
        }
    }

    pub fn connect(&mut self, edge: GraphEdge) -> Result<(), AudioError> {
        match &mut self.engine {
            Engine::Live { io: Some(io), .. } => io.issue(|ctrl| ctrl.connect(edge)),
            Engine::Live { io: None, .. } => Ok(()),
            Engine::Offline { eng, .. } => eng.graph_mut().connect(edge),
        }
    }

    pub fn disconnect(&mut self, edge: GraphEdge) {
        match &mut self.engine {
            Engine::Live { io, .. } => if let Some(io) = io { io.defer(Deferred::Disconnect(edge)); },
            Engine::Offline { eng, .. } => { eng.graph_mut().disconnect_edge(edge); }
        }
    }

    pub fn remove_node(&mut self, id: NodeId) {
        match &mut self.engine {
            Engine::Live { io, .. } => if let Some(io) = io { io.defer(Deferred::Remove(id)); },
            Engine::Offline { eng, .. } => eng.graph_mut().remove_node(id),
        }
    }

    /// The offline graph, for reads the realtime side cannot answer synchronously.
    pub fn offline_graph(&mut self) -> Option<&mut AudioGraph> {
        match &mut self.engine { Engine::Offline { eng, .. } => Some(eng.graph_mut()), _ => None }
    }

    /// Stops the context for good and frees its output slot on this thread.
    pub fn close(&mut self) {
        self.state = AudioContextState::Closed;
        self.interrupted = false;
        match &mut self.engine {
            Engine::Live { io, .. } => *io = None,
            Engine::Offline { eng, .. } => eng.close(),
        }
    }
}

fn mark_ctx_nodes(nodes: &HashMap<u64, NodeRec>, ctx: &Ctx, tr: &mut GcTracer<'_>) {
    if ctx.closed() { return; }
    for n in ctx.nodes.values().filter_map(|tid| nodes.get(tid)) {
        if !n.edges.is_empty() || (n.started && !n.ended) { tr.mark_obj(n.obj); }
        for edge in &n.edges {
            if let EdgeTarget::NodeInput { node, .. } | EdgeTarget::Param { node, .. } = edge.target {
                if let Some(dest) = ctx.nodes.get(&node).and_then(|tid| nodes.get(tid)) { tr.mark_obj(dest.obj); }
            }
        }
    }
}

impl WebAudioHost {
    /// Closes an open context and rejects everything still waiting on it; `statechange` follows.
    pub(crate) fn close_ctx(&mut self, id: u64) {
        let Some(c) = self.ctxs.get_mut(&id).filter(|c| !c.closed()) else { return };
        c.close();
        let closed = |msg: &str| Err(("InvalidStateError", msg.to_owned()));
        for cap in c.resumes.drain(..) { self.notes.push_back(Note::Settle(cap, closed("the AudioContext was closed"))); }
        if let Engine::Offline { renders, suspends, .. } = &mut c.engine {
            for r in renders.drain(..) {
                self.buffer_bytes -= r.bytes;
                self.notes.push_back(Note::Settle(r.cap, Err(("AbortError", "the OfflineAudioContext was closed".into()))));
            }
            for (_, cap) in suspends.drain(..) { self.notes.push_back(Note::Settle(cap, closed("the OfflineAudioContext was closed"))); }
        }
        self.notes.push_back(Note::Event(c.obj, "statechange"));
    }

    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        self.classes.is_some_and(|c| c.contains(class))
    }

    /// Roots what must outlive script references: open realtime contexts, rendering offline ones,
    /// connected or playing nodes of live contexts, and every pending promise and event target.
    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        self.reclaim_snapshots();
        for c in self.ctxs.values() {
            let rendering = matches!(&c.engine, Engine::Offline { renders, .. } if !renders.is_empty());
            if (!c.closed() && !c.is_offline()) || rendering {
                tr.mark_obj(c.obj);
                mark_ctx_nodes(&self.nodes, c, tr);
            }
            for cap in &c.resumes { cap.trace(tr); }
            if let Engine::Offline { renders, suspends, .. } = &c.engine {
                for r in renders { r.cap.trace(tr); }
                for (_, cap) in suspends { cap.trace(tr); }
            }
        }
        for note in &self.notes {
            match note {
                Note::Decoded(..) => {} // `decodes` owns the promise and callbacks until delivery.
                Note::Event(o, _) | Note::Started(o, _) | Note::Closed(o, _) | Note::Fault(o, _) | Note::AudioProcess(o, ..) => tr.mark_obj(*o),
                Note::Settle(cap, _) | Note::Complete(_, cap, _) | Note::Chunk(_, cap, ..) => cap.trace(tr),
                Note::Sink(o, _, cap, _) => { tr.mark_obj(*o); cap.trace(tr); }
            }
        }
        for d in self.decodes.values() {
            d.cap.trace(tr);
            for o in d.ok.iter().chain(&d.err) { tr.mark_obj(*o); }
        }
    }

    pub(crate) fn trace_object(&mut self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        let Some(c) = self.classes else { return };
        if c.buffer == class {
            if let Some(buf) = self.bufs.get(&id) {
                for &view in buf.views.iter().flatten() { tr.mark_obj(view); }
            }
        } else if c.token == class {
            if let Some(&Owner::Ctx(cid)) = self.tokens.get(&id) {
                if let Some(ctx) = self.ctxs.get(&cid) { mark_ctx_nodes(&self.nodes, ctx, tr); }
            }
        }
    }

    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        let Some(c) = self.classes else { return };
        if class == c.buffer {
            if let Some(b) = self.bufs.remove(&id) {
                let bytes = b.data.byte_size();
                if Arc::strong_count(&b.data) > 1 {
                    self.snapshots.push((Arc::downgrade(&b.data), bytes));
                } else { self.buffer_bytes -= bytes; }
            }
        } else if class == c.param {
            self.params.remove(&id);
        } else if class == c.wave {
            self.waves.remove(&id);
        } else if class == c.token {
            match self.tokens.remove(&id) {
                Some(Owner::Ctx(tid)) => if let Some(mut ctx) = self.ctxs.remove(&tid) { ctx.close(); },
                Some(Owner::Node(tid)) => if let Some(n) = self.nodes.remove(&tid) {
                    self.scripts.remove(&tid);
                    if let Some(ctx) = self.ctxs.get_mut(&n.ctx) {
                        ctx.nodes.remove(&n.id);
                        if (!ctx.closed() || ctx.is_offline()) && n.id != NodeId::DESTINATION { ctx.remove_node(n.id); }
                    }
                    if let Some(el) = n.m.element { self.captured.remove(&el); }
                    if let Some(inst) = n.worklet_instance { self.worklet_nodes.remove(&inst); }
                },
                Some(Owner::Stream(tid)) => { self.streams.remove(&tid); }
                Some(Owner::Track(tid)) => { self.tracks.remove(&tid); }
                None => {}
            }
        }
    }

    /// Closes every context (freeing its output slot here, off the audio thread) and drops all
    /// state; idempotent. Runs when a navigation starts, on document replacement and on drop.
    pub(crate) fn shutdown(&mut self) {
        for c in self.ctxs.values_mut() { c.close(); }
        let (classes, muted) = (self.classes, self.muted);
        *self = Self { classes, muted, ..Self::default() };
    }

    /// How soon a playing source of a running realtime context is due to end, so its `ended`
    /// event is taken on time while nothing else wakes the page; then every 10 ms until the
    /// renderer reports it. Pending retirements also need a turn. O(contexts + nodes).
    pub(crate) fn next_wakeup(&self) -> Option<std::time::Duration> {
        // A burst can fill the return ring after this turn, even for a suspended or muted
        // context. Keep servicing it until every accepted command has had a control-side drain.
        let pending = self.ctxs.values().any(|c| matches!(&c.engine, Engine::Live { io: Some(io), .. }
            if io.sent != io.drained || !io.pending.is_empty()));
        // A running `ScriptProcessorNode` fills a block every buffer period.
        let mut soonest: Option<f64> = self.scripts.values()
            .filter_map(|s| self.ctxs.get(&s.ctx).filter(|c| !c.is_offline() && c.state == AudioContextState::Running)
                .map(|c| s.size as f64 / f64::from(c.sample_rate)))
            .chain(pending.then_some(0.010))
            .reduce(f64::min);
        for n in self.nodes.values().filter(|n| n.started && !n.ended) {
            let natural = n.ends_at.filter(|_| !n.m.looping.0);
            let Some(end) = natural.into_iter().chain(n.stop_at).reduce(f64::min) else { continue };
            let Some(c) = self.ctxs.get(&n.ctx).filter(|c| c.state == AudioContextState::Running && !c.closed()) else { continue };
            let Engine::Live { ctrl, .. } = &c.engine else { continue };
            let left = (end - ctrl.current_time()).max(0.0);
            soonest = Some(soonest.map_or(left, |s| s.min(left)));
        }
        // A finite JS time can lie past what a `Duration` holds: such a source stays dormant.
        soonest.and_then(|s| std::time::Duration::try_from_secs_f64(s).ok()).map(|d| d.max(std::time::Duration::from_millis(10)))
    }

    pub(crate) fn has_pending_work(&self) -> bool {
        !self.notes.is_empty()
            || !self.faults.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
            || self.decoder.as_ref().is_some_and(|d| d.ready.load(Ordering::Acquire))
            || self.ctxs.values().any(|c| match &c.engine {
                Engine::Offline { eng, .. } => eng.has_queued_render() && eng.state() == AudioContextState::Running,
                Engine::Live { .. } => false,
            })
    }

    /// Tab mute: the mixer renders nothing from a muted context's slot (it only drains commands).
    pub(crate) fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        for c in self.ctxs.values() {
            if let Engine::Live { io: Some(io), .. } = &c.engine {
                if let Some(out) = &io.out { out.set_muted(muted); }
            }
        }
    }

    /// A user gesture: contexts held by autoplay gating, and pending `resume()` calls, start.
    pub(crate) fn notify_user_gesture(&mut self) {
        self.gesture = true;
        for c in self.ctxs.values_mut() {
            let Engine::Live { io: Some(io), .. } = &mut c.engine else { continue };
            if c.state != AudioContextState::Suspended || c.interrupted || (c.user_suspended && c.resumes.is_empty()) { continue; }
            io.set_running(true);
            (c.state, c.user_suspended) = (AudioContextState::Running, false);
            self.notes.push_back(Note::Event(c.obj, "statechange"));
            for cap in c.resumes.drain(..) { self.notes.push_back(Note::Settle(cap, Ok(()))); }
        }
    }

    /// Whether a new realtime context may start running without waiting for a gesture.
    pub(crate) fn may_autoplay(&self, policy: AudioAutoplayPolicy) -> bool {
        policy == AudioAutoplayPolicy::Allow || self.gesture
    }

    /// Starts a realtime context: the engine pair, and the host output slot when there is one.
    pub(crate) fn new_live(h: &WebHost, sample_rate: f32, quantum: usize) -> Result<Engine, AudioError> {
        let (limits, policy) = (h.config.audio_limits, engine_policy(h.config.web_audio_policy));
        let (ctrl, renderer) = AudioContextController::new_pair_with_quantum(sample_rate, limits, policy, quantum)?;
        let no_output = Arc::new(AtomicBool::new(false));
        let Some(backend) = &h.config.media_backend else {
            return Ok(LiveIo::new(ctrl, None, Some(renderer), no_output));
        };
        let source = LiveRender { renderer, no_output: no_output.clone() };
        if let Some(out) = backend.attach_audio_render(Box::new(source)) {
            out.set_muted(h.sub.audio.muted);
            return Ok(LiveIo::new(ctrl, Some(out), None, no_output));
        }
        // No host output (or every slot taken): a fresh pair whose renderer only drains commands.
        let (ctrl, renderer) = AudioContextController::new_pair_with_quantum(sample_rate, limits, policy, quantum)?;
        Ok(LiveIo::new(ctrl, None, Some(renderer), no_output))
    }

    /// The common allocation path is constant-time. Recheck outstanding graph references
    /// on pressure, when sizing a decode, and at GC, not on every buffer or every frame.
    pub fn available_bytes(&mut self, limit: usize, needed: usize) -> usize {
        let free = limit.saturating_sub(self.buffer_bytes);
        if needed <= free { return free; }
        self.reclaim_snapshots();
        limit.saturating_sub(self.buffer_bytes)
    }

    fn reclaim_snapshots(&mut self) {
        self.snapshots.retain(|(owner, bytes)| {
            if owner.strong_count() != 0 { return true; }
            self.buffer_bytes -= bytes;
            false
        });
    }

    pub(crate) fn submit_decode(&mut self, config: &crate::RuntimeConfig, id: u64, bytes: Vec<u8>, sample_rate: f32) {
        if self.decoder.is_none() {
            match DecodeWorker::start(config) {
                Ok(worker) => self.decoder = Some(worker),
                Err(e) => {
                    self.notes.push_back(Note::Decoded(id, Err(AudioError::Encoding(format!("audio decode worker: {e}")))));
                    return;
                }
            }
        }
        let worker = self.decoder.as_mut().unwrap();
        // Transferred ArrayBuffers cease to count against the JS heap. Bound their backlog
        // separately from decoded PCM so a WAV header does not eat into a small output quota.
        if bytes.capacity() > config.max_js_heap_bytes.saturating_sub(worker.input_bytes) {
            self.notes.push_back(Note::Decoded(id, Err(AudioError::Encoding("audio decode input exceeds memory budget".into()))));
            return;
        }
        worker.input_bytes += bytes.capacity();
        worker.queued.push_back(DecodeJob { id, bytes, sample_rate });
        self.start_decode(config);
    }

    fn start_decode(&mut self, config: &crate::RuntimeConfig) {
        if !self.decoder.as_ref().is_some_and(|d| d.active.is_none() && !d.queued.is_empty()) { return; }
        let limit = buffer_limit(config);
        let max = self.available_bytes(limit, limit);
        let worker = self.decoder.as_mut().unwrap();
        let job = worker.queued.pop_front().unwrap();
        let (id, bytes) = (job.id, job.bytes.capacity());
        if worker.tx.try_send((job, max)).is_ok() {
            worker.active = Some((id, bytes));
        } else {
            // A second send is impossible until the previous result has arrived.
            self.notes.push_back(Note::Decoded(id, Err(AudioError::Encoding("audio decode worker stopped".into()))));
            for job in worker.queued.drain(..) {
                self.notes.push_back(Note::Decoded(job.id, Err(AudioError::Encoding("audio decode worker stopped".into()))));
            }
            self.decoder = None;
        }
    }

    fn take_decoded(&mut self) {
        let Some(worker) = &mut self.decoder else { return };
        if !worker.ready.swap(false, Ordering::AcqRel) { return; }
        let Some((id, _)) = worker.active else { return };
        let result = worker.rx.try_recv().unwrap_or_else(|_| Err(AudioError::Encoding("audio decode worker stopped".into())));
        self.notes.push_back(Note::Decoded(id, result));
    }

    /// Engine events and offline progress since the last turn, as notes.
    fn poll_engines(&mut self) {
        let mut ended = Vec::new();
        for (&cid, c) in self.ctxs.iter_mut() {
            crate::audio_js::pump_offline(c);
            match &mut c.engine {
                Engine::Live { io, .. } => {
                    let Some(io) = io else { continue };
                    io.drain();
                    let _ = io.flush_pending();
                    while let Some(ev) = io.control.poll_event() {
                        if let GraphEvent::SourceEnded { node } = ev { ended.push((cid, node)); }
                    }
                    take_blocks(&self.scripts, cid, &mut self.notes);
                }
                Engine::Offline { eng, renders, suspends } => {
                    if !eng.has_queued_render() || eng.state() != AudioContextState::Running { continue; }
                    let step = eng.step_quanta(OFFLINE_QUANTA_PER_TURN);
                    for ev in eng.drain_events() {
                        if let GraphEvent::SourceEnded { node } = ev { ended.push((cid, node)); }
                    }
                    // A block or a processor error from these quanta reports before `complete`.
                    take_blocks(&self.scripts, cid, &mut self.notes);
                    take_faults(&self.faults, &self.worklet_nodes, &self.nodes, (cid, &c.nodes), &mut self.notes);
                    match step {
                        OfflineStepResult::InProgress => {}
                        OfflineStepResult::Suspended { frame } => {
                            c.state = AudioContextState::Suspended;
                            self.notes.push_back(Note::Event(c.obj, "statechange"));
                            let (due, rest): (Vec<_>, Vec<_>) = std::mem::take(suspends).into_iter().partition(|(f, _)| *f == frame);
                            *suspends = rest;
                            for (_, cap) in due { self.notes.push_back(Note::Settle(cap, Ok(()))); }
                        }
                        OfflineStepResult::Chunk(buf) => {
                            if let Some(r) = renders.pop_front() {
                                debug_assert_eq!(r.bytes, buf.byte_size());
                                self.notes.push_back(Note::Chunk(cid, r.cap, buf, false));
                            }
                        }
                        OfflineStepResult::Completed(buf) => {
                            for (_, cap) in suspends.drain(..) { self.notes.push_back(Note::Settle(cap, Err(("InvalidStateError", "rendering finished".into())))); }
                            match renders.pop_front() {
                                Some(Render { cap, whole: true, bytes, .. }) => {
                                    debug_assert_eq!(bytes, buf.byte_size());
                                    self.notes.push_back(Note::Complete(cid, cap, buf));
                                    self.notes.push_back(Note::Closed(c.obj, cid));
                                }
                                Some(Render { cap, whole: false, bytes, .. }) => {
                                    debug_assert_eq!(bytes, buf.byte_size());
                                    self.notes.push_back(Note::Chunk(cid, cap, buf, true));
                                }
                                None => {}
                            }
                        }
                    }
                }
            }
        }
        for (&cid, c) in &self.ctxs { take_faults(&self.faults, &self.worklet_nodes, &self.nodes, (cid, &c.nodes), &mut self.notes); }
        // What is left belongs to nodes already collected.
        self.faults.lock().unwrap_or_else(|e| e.into_inner()).retain(|f| self.worklet_nodes.contains_key(&f.instance));
        for (cid, node) in ended {
            let Some(&tid) = self.ctxs.get(&cid).and_then(|c| c.nodes.get(&node)) else { continue };
            if let Some(n) = self.nodes.get_mut(&tid) {
                n.ended = true;
                self.notes.push_back(Note::Event(n.obj, "ended"));
            }
        }
    }
}

/// Queues the `audioprocess` events of context `cid`'s filled blocks.
fn take_blocks(scripts: &HashMap<u64, ScriptRec>, cid: u64, notes: &mut VecDeque<Note>) {
    for (&node, script) in scripts.iter().filter(|(_, s)| s.ctx == cid) {
        while let Some(block) = script.io.poll() { notes.push_back(Note::AudioProcess(script.obj, node, block)); }
    }
}

/// Moves the faults of context `ctx`'s worklet nodes into `notes`, as `processorerror` events.
fn take_faults(faults: &std::sync::Mutex<Vec<ProcessorFault>>, at: &HashMap<u64, (u64, NodeId)>, nodes: &HashMap<u64, NodeRec>,
    (cid, ctx_nodes): (u64, &HashMap<NodeId, u64>), notes: &mut VecDeque<Note>) {
    let mut list = faults.lock().unwrap_or_else(|e| e.into_inner());
    let mut i = 0;
    while i < list.len() {
        match at.get(&list[i].instance) {
            Some(&(c, node)) if c == cid => {
                let fault = list.remove(i);
                if let Some(n) = ctx_nodes.get(&node).and_then(|t| nodes.get(t)) { notes.push_back(Note::Fault(n.obj, fault)); }
            }
            _ => i += 1,
        }
    }
}

/// Wires `createMediaElementSource(el)`: the element's voice feeds a ring the node drains, and the
/// node reads the element's taint flag (silence while the media is cross-origin without CORS).
pub(crate) fn attach_media_element(h: &mut WebHost, el: DomNode) -> NodeSpec {
    let ring = Arc::new(AudioSampleRing::new(2, TAP_RING_FRAMES, 48_000));
    let tap: Arc<dyn MediaAudioTap> = Arc::new(RingTap(ring.clone()));
    let p = crate::html_media::ensure_player(h, el);
    p.audio_tap = Some(tap.clone());
    if let Some(s) = &mut p.session { s.set_audio_tap(Some(tap)); }
    NodeSpec::MediaElementSource { ring, taint_flag: p.taint_flag.clone() }
}

impl PageSession {
    /// One turn of WebAudio: engine events, offline rendering, finished decodes, then the events,
    /// promises and callbacks they produce.
    pub(crate) fn step_webaudio(&mut self, events: &mut Events) {
        if self.host.sub.audio.classes.is_none() { return; }
        // A removed or navigated frame takes its contexts with it.
        let h = &self.host;
        let gone: Vec<u64> = h.sub.audio.ctxs.iter().filter(|(_, c)| !c.closed() && !h.is_active_doc(c.doc)).map(|(&id, _)| id).collect();
        let a = &mut self.host.sub.audio;
        for id in gone { a.close_ctx(id); }
        a.stats.clear();
        self.update_interruptions();
        let a = &mut self.host.sub.audio;
        a.poll_engines();
        a.take_decoded();
        // Each event, settlement and decode is its own task: a microtask checkpoint follows it,
        // so a promise continuation sees the state the next task finds. Notes wait in the queue
        // (where `mark_roots` keeps their targets) until their task; those the tasks queue run
        // next turn.
        for _ in 0..a.notes.len() {
            let Some(note) = self.host.sub.audio.notes.pop_front() else { break };
            if !self.run_js_task(events, |cx| deliver(cx, note)) { return; }
        }
        self.host.sub.audio.start_decode(&self.host.config);
    }
}

/// Whether the frames from `doc` up to the page are all shown: laid out with room, and not
/// `visibility: hidden`. A frame not yet styled or laid out counts as shown.
pub(crate) fn doc_visible(h: &WebHost, mut doc: DomNode) -> bool {
    while doc != h.page.doc {
        let Some(&iframe) = h.frames.by_doc.get(&doc) else { return true };
        if h.frames.popups.contains_key(&iframe) { return true; }
        if let Some(style) = h.holder_styles(iframe).and_then(|s| s.elements.get(&iframe)) {
            if style.box_style.display == Display::None || style.inherited.visibility != Visibility::Visible { return false; }
            let boxed = h.holder_tree(iframe).and_then(|t| t.find(layout_id(iframe)));
            if boxed.is_some_and(|n| n.content_box.width <= 0.0 || n.content_box.height <= 0.0) { return false; }
        }
        doc = h.owner_document(iframe);
    }
    true
}

impl WebHost {
    /// Whether `doc` is out of sight and its frames' policy forbids playing sound there.
    pub(crate) fn playback_barred(&self, doc: DomNode) -> bool {
        doc != self.page.doc && !self.feature_allowed(doc, "media-playback-while-not-visible", true) && !doc_visible(self, doc)
    }
}

impl PageSession {
    /// A running realtime context whose frame went out of sight is interrupted; showing the frame
    /// resumes it. A context script suspended stays so.
    fn update_interruptions(&mut self) {
        let h = &self.host;
        let flips: Vec<(u64, bool)> = h.sub.audio.ctxs.iter()
            .filter(|(_, c)| !c.is_offline() && !c.closed() && c.doc != h.page.doc && (c.interrupted || c.state == AudioContextState::Running))
            .filter_map(|(&id, c)| {
                let barred = h.playback_barred(c.doc);
                (barred != c.interrupted).then_some((id, barred))
            }).collect();
        let a = &mut self.host.sub.audio;
        for (id, barred) in flips {
            let Some(c) = a.ctxs.get_mut(&id) else { continue };
            let Engine::Live { io: Some(io), .. } = &mut c.engine else { continue };
            io.set_running(!barred);
            c.interrupted = barred;
            c.state = if barred { AudioContextState::Suspended } else { AudioContextState::Running };
            a.notes.push_back(Note::Event(c.obj, "statechange"));
            if !barred { for cap in c.resumes.drain(..) { a.notes.push_back(Note::Settle(cap, Ok(()))); } }
        }
    }
}

pub(crate) fn fire(cx: &mut JsContext, target: ObjId, kind: &str, class: &str, extra: Option<(&'static str, JsValue)>) -> JsResult<()> {
    let ev = with_host(cx, |vm, h| Ok(h.new_event(vm, class, LiveEvent::new(kind, false, false, JsValue::UNDEFINED)).1))?;
    if let (Some((k, v)), Some(o)) = (extra, ev.as_obj()) { with_host(cx, |vm, h| { set_slot(vm, h, o, k, v); Ok(()) })?; }
    dispatch(cx, JsValue::from_obj(target), ev).map(|_| ())
}

fn deliver(cx: &mut JsContext, note: Note) -> JsResult<()> {
    // The note left the rooted queue: its target stays rooted for the task.
    let mark = cx.root_mark();
    if let Note::Event(o, _) | Note::Started(o, _) | Note::Closed(o, _) | Note::Fault(o, _) | Note::AudioProcess(o, ..) = &note { cx.root(JsValue::from_obj(*o)); }
    if let Note::Sink(o, ..) = &note { cx.root(JsValue::from_obj(*o)); }
    let r = deliver_note(cx, note);
    cx.root_reset(mark);
    r
}

fn deliver_note(cx: &mut JsContext, note: Note) -> JsResult<()> {
    match note {
        Note::Decoded(job, result) => deliver_decoded(cx, job, result),
        Note::Event(obj, kind) => fire(cx, obj, kind, "Event", None),
        Note::AudioProcess(_, node, block) => crate::audio_js::deliver_audio_process(cx, node, block),
        Note::Sink(obj, id, cap, sink) => crate::audio_js::deliver_sink(cx, obj, id, cap, sink),
        Note::Started(obj, id) | Note::Closed(obj, id) => {
            let closing = matches!(note, Note::Closed(..));
            let changed = with_host(cx, |_, h| Ok(audio(h).ctxs.get_mut(&id).is_some_and(|c| {
                let to = if closing { AudioContextState::Closed } else { AudioContextState::Running };
                let due = closing || (c.state == AudioContextState::Suspended && !c.user_suspended && !c.interrupted);
                if due { c.state = to; }
                due
            })))?;
            if changed { fire(cx, obj, "statechange", "Event", None) } else { Ok(()) }
        }
        Note::Fault(obj, f) => {
            let ev = with_host(cx, |vm, h| {
                let mut live = LiveEvent::new("processorerror", false, false, JsValue::UNDEFINED);
                live.trusted = true;
                let ev = h.new_event(vm, "ErrorEvent", live).1;
                if let Some(o) = ev.as_obj() {
                    vm.temp_roots.push(ev);
                    let (message, filename) = (vm.new_string(&f.message), vm.new_string(&f.filename));
                    crate::js_host::field(vm, o, "message", message);
                    crate::js_host::field(vm, o, "filename", filename);
                    crate::js_host::field(vm, o, "lineno", JsValue::number(f64::from(f.lineno)));
                    crate::js_host::field(vm, o, "colno", JsValue::number(f64::from(f.colno)));
                    vm.temp_roots.pop();
                }
                Ok(ev)
            })?;
            dispatch(cx, JsValue::from_obj(obj), ev).map(|_| ())
        }
        Note::Settle(cap, res) => {
            let mark = cx.root_mark();
            cap.root(cx);
            let v = match res {
                Ok(()) => Ok(JsValue::UNDEFINED),
                Err((name, msg)) => Err(with_host(cx, |vm, h| Ok(h.dom_exception(vm, name, &msg)))?),
            };
            let r = cap.settle(cx, v).map(|_| ());
            cx.root_reset(mark);
            r
        }
        Note::Chunk(cid, cap, buf, last) => {
            let mark = cx.root_mark();
            cap.root(cx);
            let buf = with_host(cx, |vm, h| Ok(crate::audio_js::wrap_buffer(vm, h, buf)))?;
            cx.root(buf);
            // The promise resolves while the context still reads "running".
            let mut r = cap.settle(cx, Ok(buf)).map(|_| ());
            if last && r.is_ok() {
                let obj = with_host(cx, |_, h| Ok(audio(h).ctxs.get_mut(&cid).filter(|c| !c.closed()).map(|c| { c.state = AudioContextState::Closed; c.obj })))?;
                if let Some(o) = obj { r = fire(cx, o, "statechange", "Event", None); }
            }
            cx.root_reset(mark);
            r
        }
        Note::Complete(cid, cap, buf) => {
            let mark = cx.root_mark();
            cap.root(cx);
            let obj = with_host(cx, |_, h| Ok(h.sub.audio.ctxs.get_mut(&cid).map(|c| { c.state = AudioContextState::Closed; c.obj })))?;
            let buf = with_host(cx, |vm, h| Ok(crate::audio_js::wrap_buffer(vm, h, buf)))?;
            cx.root(buf);
            if let Some(o) = obj { fire(cx, o, "complete", "OfflineAudioCompletionEvent", Some(("renderedBuffer", buf)))?; }
            let r = cap.settle(cx, Ok(buf)).map(|_| ());
            cx.root_reset(mark);
            r
        }
    }
}

fn deliver_decoded(cx: &mut JsContext, job: u64, res: Result<AudioBufferData, AudioError>) -> JsResult<()> {
    let Some(d) = with_host(cx, |_, h| {
        let a = audio(h);
        if let Some(worker) = &mut a.decoder {
            if let Some((_, bytes)) = worker.active.take_if(|(id, _)| *id == job) { worker.input_bytes -= bytes; }
        }
        Ok(a.decodes.remove(&job))
    })? else { return Ok(()) };
    let mark = cx.root_mark();
    d.cap.root(cx);
    for &cb in d.ok.iter().chain(&d.err) { cx.root(JsValue::from_obj(cb)); }
    let value = with_host(cx, |vm, h| match res {
        Ok(data) => crate::audio_js::new_buffer(vm, h, data),
        Err(e) => Err(audio_err(vm, h, e)),
    });
    let (cb, arg) = match &value { Ok(v) => (d.ok, *v), Err(JsException::Thrown(e)) => (d.err, *e), Err(_) => (None, JsValue::UNDEFINED) };
    cx.root(arg);
    let mut r = d.cap.settle(cx, value).map(|_| ());
    if let Some(f) = cb.filter(|_| r.is_ok()) {
        r = match cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[arg]) {
            Err(JsException::Thrown(e)) => crate::js_host::report_throw(cx, e),
            Err(e) => Err(e),
            Ok(_) => Ok(()),
        };
    }
    cx.root_reset(mark);
    r
}
