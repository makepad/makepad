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
use crate::session::{Events, PageSession};
use makepad_js::error::{JsException, JsResult};
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId};
use makepad_web_audio::{
    decode_audio_data, AnalyserState, AudioBufferData, AudioContextController, AudioContextState, AudioError,
    AudioGraph, AudioSampleRing, ChannelCountMode, ChannelInterpretation, EdgeTarget, GraphCommand, GraphEdge, GraphEvent,
    IirFilterState, NodeId, NodeKind, NodeSpec, OfflineRenderEngine, OfflineStepResult, RealtimeAudioRenderer,
};
use makepad_web_dom::NodeId as DomNode;
use makepad_web_types::media::{AudioOutputHandle, AudioRenderSource, MediaAudioTap};
use makepad_web_types::{AudioAutoplayPolicy, WebAudioPolicy};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

/// Render quanta an `OfflineAudioContext` advances per turn.
pub(crate) const OFFLINE_QUANTA_PER_TURN: usize = 4_096;
/// Frames of the ring between a tapped media element and its source node (~680 ms at 48 kHz).
const TAP_RING_FRAMES: usize = 32_768;

#[derive(Clone, Copy)]
pub(crate) struct Classes { pub token: HostClassId, pub param: HostClassId, pub buffer: HostClassId, pub wave: HostClassId, pub listener: HostClassId }

/// Which wrapper a collected token stood for.
#[derive(Clone, Copy)]
pub(crate) enum Owner { Ctx(u64), Node(u64), Stream(u64), Track(u64) }

pub(crate) enum Engine {
    /// A realtime context; `local` keeps the renderer when the host has no output for it.
    Live { ctrl: AudioContextController, out: Option<AudioOutputHandle>, local: Option<RealtimeAudioRenderer> },
    Offline { eng: OfflineRenderEngine, render: Option<Capability>, suspends: Vec<(u64, Capability)> },
}

pub(crate) struct Ctx {
    pub obj: ObjId,
    pub engine: Engine,
    pub sample_rate: f32,
    pub state: AudioContextState,
    /// Suspended by script (`suspend()`), so a user gesture does not start it.
    pub user_suspended: bool,
    pub resumes: Vec<Capability>,
    pub nodes: HashMap<NodeId, u64>,
    /// The document whose script made it: its origin and base URL (a frame's, not the page's).
    pub doc: DomNode,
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

/// One channel of an `AudioBuffer`: in Rust until script asks for it, then in a `Float32Array`.
pub(crate) enum Chan { Rust(Vec<f32>), Js(ObjId) }

pub(crate) struct BufRec { pub sample_rate: f32, pub length: usize, pub chans: Vec<Chan>, pub bytes: usize }

pub(crate) struct StreamRec { pub ring: Option<Arc<AudioSampleRing>>, pub tracks: Vec<u64>, pub id: String }
pub(crate) struct TrackRec { pub obj: ObjId, pub enabled: Arc<AtomicBool>, pub muted: Arc<AtomicBool>, pub ended: Arc<AtomicBool>, pub id: String }

/// What the next turn delivers to script.
pub(crate) enum Note {
    Event(ObjId, &'static str),
    Settle(Capability, Result<(), (&'static str, String)>),
    Complete(u64, Capability, Option<AudioBufferData>),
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
type DecodeDone = (u64, Result<AudioBufferData, AudioError>);

struct DecodeWorker { tx: Sender<(u64, Vec<u8>, f32, usize)>, rx: Receiver<DecodeDone>, ready: Arc<AtomicUsize> }

#[derive(Default)]
pub(crate) struct WebAudioHost {
    pub classes: Option<Classes>,
    pub tokens: HashMap<u64, Owner>,
    pub ctxs: HashMap<u64, Ctx>,
    pub nodes: HashMap<u64, NodeRec>,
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
    pub buffer_bytes: usize,
    pub captured: HashSet<DomNode>,
}

/// The engine's renderer as the host's output slot sees it.
struct LiveRender(RealtimeAudioRenderer);
impl AudioRenderSource for LiveRender {
    fn render_add(&mut self, rate: u32, t: u64, l: &mut [f32], r: &mut [f32]) -> bool { self.0.render_add(rate, t, l, r) }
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
            Engine::Live { ctrl, local, .. } => { pump(local); ctrl.send(cmd) }
            Engine::Offline { eng, .. } => { apply_offline(eng.graph_mut(), cmd); Ok(()) }
        }
    }

    pub fn create_node(&mut self, spec: NodeSpec) -> Result<NodeId, AudioError> {
        if let Engine::Live { local, .. } = &mut self.engine { pump(local); }
        match &mut self.engine {
            Engine::Live { ctrl, .. } => ctrl.create_node(spec),
            Engine::Offline { eng, .. } => eng.graph_mut().add_node(spec),
        }
    }

    pub fn connect(&mut self, edge: GraphEdge) -> Result<(), AudioError> {
        match &mut self.engine {
            Engine::Live { ctrl, local, .. } => { pump(local); ctrl.connect(edge) }
            Engine::Offline { eng, .. } => eng.graph_mut().connect(edge),
        }
    }

    pub fn disconnect(&mut self, edge: GraphEdge) {
        match &mut self.engine {
            Engine::Live { ctrl, local, .. } => { pump(local); let _ = ctrl.disconnect(edge); }
            Engine::Offline { eng, .. } => { eng.graph_mut().disconnect_edge(edge); }
        }
    }

    pub fn remove_node(&mut self, id: NodeId) {
        match &mut self.engine {
            Engine::Live { ctrl, local, .. } => { pump(local); let _ = ctrl.remove_node(id); }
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
        if let Engine::Live { ctrl, out, local } = &mut self.engine {
            let _ = ctrl.close();
            if let Some(mut o) = out.take() { o.close(); }
            *local = None;
        }
    }
}

/// Drains a host-less renderer's command queue without rendering (each call takes up to one
/// quantum's command budget; the queue holds 4 096).
fn pump(local: &mut Option<RealtimeAudioRenderer>) {
    if let Some(r) = local {
        for _ in 0..32 { r.render_add(48_000, 0, &mut [], &mut []); }
    }
}

/// Applies `cmd` to an offline graph on this thread, as the realtime renderer does on its own.
fn apply_offline(g: &mut AudioGraph, cmd: GraphCommand) {
    use makepad_web_audio::OscillatorType;
    let now = g.current_time();
    fn node(g: &mut AudioGraph, id: NodeId) -> Option<&mut NodeKind> { g.node_mut(id).map(|n| &mut n.kind) }
    match cmd {
        GraphCommand::AddNode { id, node } => { let _ = g.insert_preallocated_node(id, node); }
        GraphCommand::RemoveNode { id } => g.remove_node(id),
        GraphCommand::Connect(e) => { let _ = g.connect(e); }
        GraphCommand::Disconnect(e) => { g.disconnect_edge(e); }
        GraphCommand::DisconnectAllFrom { src_node, src_output } => g.disconnect_all_from(src_node, src_output),
        GraphCommand::SetChannelConfig { node, channel_count, mode, interpretation } => {
            if let Some(n) = g.node_mut(node) { let _ = n.set_channel_config(channel_count, mode, interpretation); }
        }
        GraphCommand::ParamSetValue { node: n, param, value } => {
            if let Some(p) = node(g, n).and_then(|k| k.param_mut(param)) { p.set_value(value); }
        }
        GraphCommand::ParamSchedule { node: n, param, event } => {
            if let Some(p) = node(g, n).and_then(|k| k.param_mut(param)) { let _ = p.schedule_event(event, now); }
        }
        GraphCommand::ParamCancel { node: n, param, cancel_time } => {
            if let Some(p) = node(g, n).and_then(|k| k.param_mut(param)) { let _ = p.cancel_scheduled_values(cancel_time, &mut drop); }
        }
        GraphCommand::ParamCancelAndHold { node: n, param, cancel_time } => {
            if let Some(p) = node(g, n).and_then(|k| k.param_mut(param)) { let _ = p.cancel_and_hold_at_time(cancel_time, &mut drop); }
        }
        GraphCommand::ParamSetRate { node: n, param, rate } => {
            if let Some(p) = node(g, n).and_then(|k| k.param_mut(param)) { let _ = p.set_automation_rate(rate); }
        }
        GraphCommand::ListenerParamSet { param, value } => { if let Some(p) = g.listener.param_mut(param) { p.set_value(value); } }
        GraphCommand::ListenerParamSetRate { param, rate } => { if let Some(p) = g.listener.param_mut(param) { let _ = p.set_automation_rate(rate); } }
        GraphCommand::ListenerParamSchedule { param, event } => {
            if let Some(p) = g.listener.param_mut(param) { let _ = p.schedule_event(event, now); }
        }
        GraphCommand::ListenerParamCancel { param, cancel_time } => {
            if let Some(p) = g.listener.param_mut(param) { let _ = p.cancel_scheduled_values(cancel_time, &mut drop); }
        }
        GraphCommand::ListenerParamCancelAndHold { param, cancel_time } => {
            if let Some(p) = g.listener.param_mut(param) { let _ = p.cancel_and_hold_at_time(cancel_time, &mut drop); }
        }
        GraphCommand::SourceStart { node: n, when, offset, duration } => {
            match node(g, n) {
                Some(NodeKind::Oscillator(o)) => { let _ = o.start(when); }
                Some(NodeKind::AudioBufferSource(b)) => { let _ = b.start(when, offset, duration); }
                Some(NodeKind::ConstantSource(c)) => { let _ = c.start(when); }
                _ => {}
            }
            g.mark_topology_dirty();
        }
        GraphCommand::SourceStop { node: n, when } => match node(g, n) {
            Some(NodeKind::Oscillator(o)) => { let _ = o.stop(when); }
            Some(NodeKind::AudioBufferSource(b)) => { let _ = b.stop(when); }
            Some(NodeKind::ConstantSource(c)) => { let _ = c.stop(when); }
            _ => {}
        },
        GraphCommand::SetOscillatorType { node: n, osc_type } => {
            if let Some(NodeKind::Oscillator(o)) = node(g, n) { if osc_type != OscillatorType::Custom { let _ = o.set_type(osc_type); } }
        }
        GraphCommand::SetOscillatorWave { node: n, wave } => {
            if let Some(NodeKind::Oscillator(o)) = node(g, n) { let _ = o.set_periodic_wave(wave); }
        }
        GraphCommand::SetBufferSourceBuffer { node: n, buffer } => {
            if let Some(NodeKind::AudioBufferSource(b)) = node(g, n) { let _ = b.set_buffer(buffer); }
        }
        GraphCommand::SetBufferSourceLoop { node: n, loop_enabled, loop_start, loop_end } => {
            if let Some(NodeKind::AudioBufferSource(b)) = node(g, n) { (b.loop_enabled, b.loop_start, b.loop_end) = (loop_enabled, loop_start, loop_end); }
        }
        GraphCommand::SetBiquadType { node: n, filter_type } => {
            if let Some(NodeKind::BiquadFilter(f)) = node(g, n) { f.filter_type = filter_type; }
        }
        GraphCommand::SetPannerConfig { node: n, config } => {
            if let Some(NodeKind::Panner(p)) = node(g, n) { let _ = p.set_config(config); }
        }
        GraphCommand::SetWaveShaperCurve { node: n, curve } => {
            let max = g.limits().max_waveshaper_curve_len;
            if let Some(NodeKind::WaveShaper(w)) = node(g, n) { let _ = w.set_curve(curve, max); }
        }
        GraphCommand::SetWaveShaperOversample { node: n, oversample } => {
            if let Some(NodeKind::WaveShaper(w)) = node(g, n) { w.oversample = oversample; }
        }
        GraphCommand::SetConvolverIr { node: n, ir } => {
            if let Some(NodeKind::Convolver(c)) = node(g, n) { let _ = c.set_ir(ir); }
        }
        GraphCommand::SetRunning(_) | GraphCommand::Close => {}
    }
}

fn mark_ctx_nodes(nodes: &HashMap<u64, NodeRec>, cid: u64, tr: &mut GcTracer<'_>) {
    let mut fed = HashSet::new();
    for n in nodes.values().filter(|n| n.ctx == cid) {
        for e in &n.edges {
            fed.insert(match e.target { EdgeTarget::NodeInput { node, .. } | EdgeTarget::Param { node, .. } => node });
        }
    }
    for n in nodes.values() {
        if n.ctx == cid && (!n.edges.is_empty() || (n.started && !n.ended) || fed.contains(&n.id)) { tr.mark_obj(n.obj); }
    }
}

impl WebAudioHost {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        self.classes.is_some_and(|c| [c.token, c.param, c.buffer, c.wave, c.listener].contains(&class))
    }

    /// Roots what must outlive script references: open realtime contexts, rendering offline ones,
    /// connected or playing nodes of live contexts, and every pending promise and event target.
    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        let mut live = HashSet::new();
        for (&id, c) in &self.ctxs {
            let rendering = matches!(&c.engine, Engine::Offline { render: Some(_), .. });
            if (!c.closed() && !c.is_offline()) || rendering {
                tr.mark_obj(c.obj);
                live.insert(id);
            }
            for cap in &c.resumes { cap.trace(tr); }
            if let Engine::Offline { render, suspends, .. } = &c.engine {
                if let Some(cap) = render { cap.trace(tr); }
                for (_, cap) in suspends { cap.trace(tr); }
            }
        }
        // A connected or playing node of a live context, and every node it feeds (an analyser
        // that only receives keeps metering after script drops it).
        for cid in live { mark_ctx_nodes(&self.nodes, cid, tr); }
        for note in &self.notes {
            match note {
                Note::Event(o, _) | Note::Started(o, _) | Note::Closed(o, _) | Note::Fault(o, _) => tr.mark_obj(*o),
                Note::Settle(cap, _) | Note::Complete(_, cap, _) => cap.trace(tr),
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
            for ch in self.bufs.get(&id).into_iter().flat_map(|b| &b.chans) {
                if let Chan::Js(o) = ch { tr.mark_obj(*o); }
            }
        } else if c.token == class {
            if let Some(&Owner::Ctx(cid)) = self.tokens.get(&id) {
                mark_ctx_nodes(&self.nodes, cid, tr);
            }
        }
    }

    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        let Some(c) = self.classes else { return };
        if class == c.buffer {
            if let Some(b) = self.bufs.remove(&id) { self.buffer_bytes = self.buffer_bytes.saturating_sub(b.bytes); }
        } else if class == c.param {
            self.params.remove(&id);
        } else if class == c.wave {
            self.waves.remove(&id);
        } else if class == c.token {
            match self.tokens.remove(&id) {
                Some(Owner::Ctx(tid)) => if let Some(mut ctx) = self.ctxs.remove(&tid) { ctx.close(); },
                Some(Owner::Node(tid)) => if let Some(n) = self.nodes.remove(&tid) {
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
    /// renderer reports it. O(nodes); `None` while no source can end.
    pub(crate) fn next_wakeup(&self) -> Option<std::time::Duration> {
        let mut soonest: Option<f64> = None;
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
            || self.decoder.as_ref().is_some_and(|d| d.ready.load(Ordering::Acquire) > 0)
            || self.ctxs.values().any(|c| match &c.engine {
                Engine::Offline { eng, render, .. } => render.is_some() && eng.state() == AudioContextState::Running,
                Engine::Live { .. } => false,
            })
    }

    /// Tab mute: the mixer renders nothing from a muted context's slot (it only drains commands).
    pub(crate) fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        for c in self.ctxs.values() {
            if let Engine::Live { out: Some(o), .. } = &c.engine { o.set_muted(muted); }
        }
    }

    /// A user gesture: contexts held by autoplay gating, and pending `resume()` calls, start.
    pub(crate) fn notify_user_gesture(&mut self) {
        self.gesture = true;
        for c in self.ctxs.values_mut() {
            let Engine::Live { ctrl, .. } = &c.engine else { continue };
            if c.state != AudioContextState::Suspended || (c.user_suspended && c.resumes.is_empty()) { continue; }
            if ctrl.set_running(true).is_err() { continue; }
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
    pub(crate) fn new_live(h: &WebHost, sample_rate: f32) -> Result<Engine, AudioError> {
        let (limits, policy) = (h.config.audio_limits, engine_policy(h.config.web_audio_policy));
        let (ctrl, renderer) = AudioContextController::new_pair(sample_rate, limits, policy)?;
        if let Some(out) = h.config.media_backend.as_ref().and_then(|b| b.attach_audio_render(Box::new(LiveRender(renderer)))) {
            out.set_muted(h.sub.audio.muted);
            return Ok(Engine::Live { ctrl, out: Some(out), local: None });
        }
        // No host output (or every slot taken): a fresh pair whose renderer only drains commands.
        let (ctrl, renderer) = AudioContextController::new_pair(sample_rate, limits, policy)?;
        Ok(Engine::Live { ctrl, out: None, local: Some(renderer) })
    }

    /// Hands `bytes` to the document's decode worker (started on first use, ends with the document).
    pub(crate) fn submit_decode(&mut self, wake: Option<crate::WakeFn>, job: u64, bytes: Vec<u8>, sample_rate: f32, max: usize) {
        let worker = self.decoder.get_or_insert_with(|| {
            let (tx, jobs) = channel::<(u64, Vec<u8>, f32, usize)>();
            let (done, rx) = channel::<DecodeDone>();
            let ready = Arc::new(AtomicUsize::new(0));
            let r = ready.clone();
            let _ = std::thread::Builder::new().name("makepad-web-audio-decode".into()).spawn(move || {
                for (id, bytes, sr, max) in jobs {
                    let res = decode_audio_data(&bytes, sr, max, None);
                    if done.send((id, res)).is_err() { break; }
                    r.fetch_add(1, Ordering::AcqRel);
                    if let Some(w) = &wake { w(); }
                }
            });
            DecodeWorker { tx, rx, ready }
        });
        let _ = worker.tx.send((job, bytes, sample_rate, max));
    }

    fn take_decoded(&mut self) -> Vec<DecodeDone> {
        let Some(d) = &self.decoder else { return Vec::new() };
        let out: Vec<DecodeDone> = d.rx.try_iter().collect();
        d.ready.fetch_sub(out.len(), Ordering::AcqRel);
        out
    }

    /// Engine events and offline progress since the last turn, as notes.
    fn poll_engines(&mut self) {
        let mut ended = Vec::new();
        for (&cid, c) in self.ctxs.iter_mut() {
            crate::audio_js::pump_offline(c);
            match &mut c.engine {
                Engine::Live { ctrl, local, .. } => {
                    pump(local);
                    ctrl.drain_retired();
                    while let Some(ev) = ctrl.poll_event() {
                        if let GraphEvent::SourceEnded { node } = ev { ended.push((cid, node)); }
                    }
                }
                Engine::Offline { eng, render, suspends } => {
                    if render.is_none() || eng.state() != AudioContextState::Running { continue; }
                    let step = eng.step_quanta(OFFLINE_QUANTA_PER_TURN);
                    for ev in eng.drain_events() {
                        if let GraphEvent::SourceEnded { node } = ev { ended.push((cid, node)); }
                    }
                    // A processor that errored in these quanta reports before `complete`.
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
                        OfflineStepResult::Completed(buf) => {
                            for (_, cap) in suspends.drain(..) { self.notes.push_back(Note::Settle(cap, Err(("InvalidStateError", "rendering finished".into())))); }
                            if let Some(cap) = render.take() { self.notes.push_back(Note::Complete(cid, cap, Some(buf))); }
                            self.notes.push_back(Note::Closed(c.obj, cid));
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
        let a = &mut self.host.sub.audio;
        if a.classes.is_none() { return; }
        a.poll_engines();
        let mut decoded = a.take_decoded().into_iter();
        // Each event, settlement and decode is its own task: a microtask checkpoint follows it,
        // so a promise continuation sees the state the next task finds. Notes wait in the queue
        // (where `mark_roots` keeps their targets) until their task; those the tasks queue run
        // next turn.
        enum Task { Note(Note), Decoded(u64, Result<AudioBufferData, AudioError>) }
        let mut due = a.notes.len();
        loop {
            let note = if due > 0 { due -= 1; self.host.sub.audio.notes.pop_front() } else { None };
            let Some(task) = note.map(Task::Note).or_else(|| decoded.next().map(|(job, res)| Task::Decoded(job, res))) else { break };
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = self.js.as_mut() else { return };
            let res = js.with_context(Some(&mut self.host), |cx| match task {
                Task::Note(note) => deliver(cx, note),
                Task::Decoded(job, res) => deliver_decoded(cx, job, res),
            });
            self.record_ops();
            if let Err(e) = res { self.report_error(e); }
            self.microtasks(events);
        }
    }
}

fn fire(cx: &mut JsContext, target: ObjId, kind: &str, class: &str, extra: Option<(&str, JsValue)>) -> JsResult<()> {
    let ev = with_host(cx, |vm, h| Ok(h.new_event(vm, class, LiveEvent::new(kind, false, false, JsValue::UNDEFINED)).1))?;
    let mark = cx.root_mark();
    cx.root(ev);
    if let (Some((k, v)), Some(o)) = (extra, ev.as_obj()) { crate::js_host::field(cx.vm, o, k, v); }
    let r = dispatch(cx, JsValue::from_obj(target), ev).map(|_| ());
    cx.root_reset(mark);
    r
}

fn deliver(cx: &mut JsContext, note: Note) -> JsResult<()> {
    // The note left the rooted queue: its target stays rooted for the task.
    let mark = cx.root_mark();
    if let Note::Event(o, _) | Note::Started(o, _) | Note::Closed(o, _) | Note::Fault(o, _) = &note { cx.root(JsValue::from_obj(*o)); }
    let r = deliver_note(cx, note);
    cx.root_reset(mark);
    r
}

fn deliver_note(cx: &mut JsContext, note: Note) -> JsResult<()> {
    match note {
        Note::Event(obj, kind) => fire(cx, obj, kind, "Event", None),
        Note::Started(obj, id) | Note::Closed(obj, id) => {
            let closing = matches!(note, Note::Closed(..));
            let changed = with_host(cx, |_, h| Ok(audio(h).ctxs.get_mut(&id).is_some_and(|c| {
                let to = if closing { AudioContextState::Closed } else { AudioContextState::Running };
                let due = closing || (c.state == AudioContextState::Suspended && !c.user_suspended);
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
            let mark = cx.root_mark();
            cx.root(ev);
            let r = dispatch(cx, JsValue::from_obj(obj), ev).map(|_| ());
            cx.root_reset(mark);
            r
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
        Note::Complete(cid, cap, buf) => {
            let mark = cx.root_mark();
            cap.root(cx);
            let obj = with_host(cx, |_, h| Ok(h.sub.audio.ctxs.get_mut(&cid).map(|c| { c.state = AudioContextState::Closed; c.obj })))?;
            let buf = match buf { Some(b) => with_host(cx, |vm, h| Ok(crate::audio_js::new_buffer(vm, h, b)))?, None => JsValue::NULL };
            cx.root(buf);
            if let Some(o) = obj { fire(cx, o, "complete", "OfflineAudioCompletionEvent", Some(("renderedBuffer", buf)))?; }
            let r = cap.settle(cx, Ok(buf)).map(|_| ());
            cx.root_reset(mark);
            r
        }
    }
}

fn deliver_decoded(cx: &mut JsContext, job: u64, res: Result<AudioBufferData, AudioError>) -> JsResult<()> {
    let Some(d) = with_host(cx, |_, h| Ok(h.sub.audio.decodes.remove(&job)))? else { return Ok(()) };
    let mark = cx.root_mark();
    d.cap.root(cx);
    let value = with_host(cx, |vm, h| Ok(match res {
        Ok(data) => {
            let bytes = data.byte_size();
            let limit = h.config.audio_limits.max_decoded_buffer_bytes;
            if h.sub.audio.buffer_bytes + bytes > limit {
                Err(audio_err(vm, h, AudioError::QuotaExceeded(format!("decoded audio exceeds {limit} bytes"))))
            } else { Ok(crate::audio_js::new_buffer(vm, h, data)) }
        }
        Err(e) => Err(audio_err(vm, h, e)),
    }))?;
    let (cb, arg) = match &value { Ok(v) => (d.ok, *v), Err(JsException::Thrown(e)) => (d.err, *e), Err(_) => (None, JsValue::UNDEFINED) };
    cx.root(arg);
    if let Some(f) = cb { cx.root(JsValue::from_obj(f)); }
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
