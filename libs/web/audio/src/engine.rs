//! Realtime & offline WebAudio execution engines:
//! - `GraphCommand`, `GraphEvent`, `ContextTelemetry`
//! - `AudioContextController` (JS-thread controller with synchronous quota enforcement)
//! - `RealtimeAudioRenderer` (audio-thread 128-sample residual FIFO + linear DAC resampler)
//! - `OfflineRenderEngine` (deterministic quantum-stepped renderer with `suspend(t)`/`resume()`)

use crate::buffer::{
    sanitize_sample, AudioBufferData, ChannelCountMode, ChannelInterpretation,
};
use crate::graph::{AudioGraph, GraphEdge, GraphNode, NodeId, NodeKind, NodeSpec, ParamAddress, ParamIndex};
use crate::nodes_convolver::ConvolverIr;
use crate::nodes_filter::BiquadFilterType;
use crate::nodes_fx::OverSampleType;
use crate::nodes_source::{OscillatorType, PeriodicWaveData};
use crate::nodes_spatial::{PannerConfig, LISTENER_PARAM_COUNT};
use crate::param::{retire_event, AutomationRate, EventLedger, EventStore, ParamEvent};
use crate::retire::RetiredResource;
use crate::spsc::{spsc_channel, SpscConsumer, SpscProducer};
use crate::{
    AudioContextState, AudioError, AudioLimits, WebAudioPolicy, MAX_SAMPLE_RATE,
    MIN_SAMPLE_RATE, RENDER_QUANTUM_FRAMES,
};
use makepad_lock_free::UiCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

pub use crate::offline::{OfflineRenderEngine, OfflineStepResult};

/// Commands sent lock-free from the JS/controller thread to the audio thread.
pub enum GraphCommand {
    AddNode {
        id: NodeId,
        node: Box<GraphNode>,
    },
    RemoveNode {
        id: NodeId,
    },
    Connect(GraphEdge),
    Disconnect(GraphEdge),
    DisconnectAllFrom {
        src_node: NodeId,
        src_output: Option<u8>,
    },
    SetChannelConfig {
        node: NodeId,
        channel_count: Option<usize>,
        mode: Option<ChannelCountMode>,
        interpretation: Option<ChannelInterpretation>,
    },
    ParamSetValue {
        node: NodeId,
        param: ParamIndex,
        value: f32,
    },
    ParamSchedule {
        node: NodeId,
        param: ParamIndex,
        event: ParamEvent,
    },
    ParamCancel {
        node: NodeId,
        param: ParamIndex,
        cancel_time: f64,
    },
    ParamCancelAndHold {
        node: NodeId,
        param: ParamIndex,
        cancel_time: f64,
    },
    ParamSetRate {
        node: NodeId,
        param: ParamIndex,
        rate: AutomationRate,
    },
    ListenerParamSet {
        param: u8,
        value: f32,
    },
    ListenerParamSchedule {
        param: u8,
        event: ParamEvent,
    },
    ListenerParamCancel {
        param: u8,
        cancel_time: f64,
    },
    ListenerParamCancelAndHold {
        param: u8,
        cancel_time: f64,
    },
    ListenerParamSetRate {
        param: u8,
        rate: AutomationRate,
    },
    SourceStart {
        node: NodeId,
        when: f64,
        offset: Option<f64>,
        duration: Option<f64>,
    },
    SourceStop {
        node: NodeId,
        when: f64,
    },
    SetOscillatorType {
        node: NodeId,
        osc_type: OscillatorType,
    },
    SetOscillatorWave {
        node: NodeId,
        wave: Arc<PeriodicWaveData>,
    },
    SetBufferSourceBuffer {
        node: NodeId,
        buffer: Option<Arc<AudioBufferData>>,
    },
    SetBufferSourceLoop {
        node: NodeId,
        loop_enabled: bool,
        loop_start: f64,
        loop_end: f64,
    },
    SetBiquadType {
        node: NodeId,
        filter_type: BiquadFilterType,
    },
    SetPannerConfig {
        node: NodeId,
        config: PannerConfig,
    },
    SetWaveShaperCurve {
        node: NodeId,
        curve: Option<Arc<[f32]>>,
    },
    SetWaveShaperOversample {
        node: NodeId,
        oversample: OverSampleType,
    },
    SetConvolverIr {
        node: NodeId,
        ir: Option<Box<ConvolverIr>>,
    },
    SetRunning(bool),
    Close,
}

/// Asynchronous notifications sent from the audio thread back to the JS thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphEvent {
    SourceEnded { node: NodeId },
    StateChanged(AudioContextState),
}

/// Commands the first ring holds, and the largest one it grows into.
const COMMAND_RING: usize = 4096;
const MAX_COMMAND_RING: usize = 65_536;

/// What the command ring carries.
enum Message {
    Graph(GraphCommand),
    /// Larger storage for a timeline the commands behind it may outgrow.
    EventStore(ParamAddress, EventStore),
    /// The last of this ring: the commands go on in a larger one.
    Continue(SpscConsumer<Message>),
}

/// A command ring the audio thread has read to its end.
pub struct SpentQueue {
    _messages: SpscConsumer<Message>,
}

/// The timeline `cmd` may add an event to. Both threads count the commands this names.
fn event_target(cmd: &GraphCommand) -> Option<ParamAddress> {
    match *cmd {
        GraphCommand::ParamSetValue { node, param, .. }
        | GraphCommand::ParamSchedule { node, param, .. }
        | GraphCommand::ParamCancelAndHold { node, param, .. } => Some(ParamAddress::Node(node, param)),
        GraphCommand::ListenerParamSet { param, .. }
        | GraphCommand::ListenerParamSchedule { param, .. }
        | GraphCommand::ListenerParamCancelAndHold { param, .. } => Some(ParamAddress::Listener(param)),
        _ => None,
    }
}

impl AudioGraph {
    /// Apply a DSP command to either kind of graph. Only realtime commands acknowledge
    /// reservations against the controller's event ledger. The graph's retirement sink
    /// frees displaced resources here offline, or hands them back to the control thread.
    pub(crate) fn apply_command(&mut self, cmd: GraphCommand, realtime: bool) {
        use GraphCommand::*;
        use ParamAddress::{Listener, Node};

        let mut spent = None;
        match cmd {
            AddNode { id, node } => {
                let _ = self.insert_preallocated_node(id, node);
            }
            RemoveNode { id } => self.remove_node(id),
            Connect(edge) => {
                let _ = self.link(edge);
            }
            Disconnect(edge) => {
                self.disconnect_edge(edge);
            }
            DisconnectAllFrom { src_node, src_output } => self.disconnect_all_from(src_node, src_output),
            SetChannelConfig { node, channel_count, mode, interpretation } => {
                if let Some(nd) = self.node_mut(node) {
                    let _ = nd.set_channel_config(channel_count, mode, interpretation);
                }
            }
            ParamSetValue { node, param, value } => self.set_param(Node(node, param), value, realtime),
            ListenerParamSet { param, value } => self.set_param(Listener(param), value, realtime),
            ParamSchedule { node, param, event } => self.schedule(Node(node, param), event, realtime),
            ListenerParamSchedule { param, event } => self.schedule(Listener(param), event, realtime),
            ParamCancel { node, param, cancel_time } => self.cancel(Node(node, param), cancel_time),
            ListenerParamCancel { param, cancel_time } => self.cancel(Listener(param), cancel_time),
            ParamCancelAndHold { node, param, cancel_time } => {
                self.cancel_and_hold(Node(node, param), cancel_time, realtime);
            }
            ListenerParamCancelAndHold { param, cancel_time } => {
                self.cancel_and_hold(Listener(param), cancel_time, realtime);
            }
            ParamSetRate { node, param, rate } => self.set_rate(Node(node, param), rate),
            ListenerParamSetRate { param, rate } => self.set_rate(Listener(param), rate),
            SourceStart { node, when, offset, duration } => {
                let _ = match self.node_kind_mut(node) {
                    Some(NodeKind::Oscillator(o)) => o.start(when),
                    Some(NodeKind::AudioBufferSource(b)) => b.start(when, offset, duration),
                    Some(NodeKind::ConstantSource(c)) => c.start(when),
                    _ => Ok(()),
                };
                self.mark_topology_dirty();
            }
            SourceStop { node, when } => {
                let _ = match self.node_kind_mut(node) {
                    Some(NodeKind::Oscillator(o)) => o.stop(when),
                    Some(NodeKind::AudioBufferSource(b)) => b.stop(when),
                    Some(NodeKind::ConstantSource(c)) => c.stop(when),
                    _ => Ok(()),
                };
            }
            SetOscillatorType { node, osc_type } => {
                if let Some(NodeKind::Oscillator(o)) = self.node_kind_mut(node) {
                    let _ = o.set_type(osc_type);
                }
            }
            SetOscillatorWave { node, wave } => {
                spent = match self.node_kind_mut(node) {
                    Some(NodeKind::Oscillator(o)) => o.set_periodic_wave(wave),
                    _ => Some(wave),
                }
                .map(RetiredResource::Wave);
            }
            SetBufferSourceBuffer { node, buffer } => {
                spent = match self.node_kind_mut(node) {
                    Some(NodeKind::AudioBufferSource(b)) => b.set_buffer(buffer).unwrap_or_else(Some),
                    _ => buffer,
                }
                .map(RetiredResource::Buffer);
            }
            SetBufferSourceLoop { node, loop_enabled, loop_start, loop_end } => {
                if let Some(NodeKind::AudioBufferSource(b)) = self.node_kind_mut(node) {
                    b.loop_enabled = loop_enabled;
                    b.loop_start = loop_start;
                    b.loop_end = loop_end;
                }
            }
            SetBiquadType { node, filter_type } => {
                if let Some(NodeKind::BiquadFilter(f)) = self.node_kind_mut(node) {
                    f.filter_type = filter_type;
                }
            }
            SetPannerConfig { node, config } => {
                if let Some(NodeKind::Panner(p)) = self.node_kind_mut(node) {
                    let _ = p.set_config(config);
                }
            }
            SetWaveShaperCurve { node, curve } => {
                let max_len = self.limits().max_waveshaper_curve_len;
                spent = match self.node_kind_mut(node) {
                    Some(NodeKind::WaveShaper(ws)) => ws.set_curve(curve, max_len).unwrap_or_else(Some),
                    _ => curve,
                }
                .map(RetiredResource::Curve);
            }
            SetWaveShaperOversample { node, oversample } => {
                if let Some(NodeKind::WaveShaper(ws)) = self.node_kind_mut(node) {
                    ws.oversample = oversample;
                }
            }
            SetConvolverIr { node, ir } => {
                spent = match self.node_kind_mut(node) {
                    Some(NodeKind::Convolver(cv)) => cv.set_ir(ir),
                    _ => ir,
                }
                .map(RetiredResource::ConvolverIr);
            }
            // Renderer state changes are handled by the realtime renderer itself.
            SetRunning(_) | Close => {}
        }
        if let Some(spent) = spent {
            self.retirement.retire(spent);
        }
    }

    fn node_kind_mut(&mut self, node: NodeId) -> Option<&mut NodeKind> {
        self.node_mut(node).map(|nd| &mut nd.kind)
    }

    fn set_param(&mut self, at: ParamAddress, value: f32, realtime: bool) {
        if let Some((param, _)) = self.timeline(at) {
            param.set_value(value);
            if realtime {
                param.count_command();
            }
        }
    }

    fn schedule(&mut self, at: ParamAddress, event: ParamEvent, realtime: bool) {
        let now = self.current_time();
        match self.timeline(at) {
            Some((param, retired)) => {
                let _ = param.schedule(event, now, retired);
                if realtime {
                    param.count_command();
                }
            }
            None => retire_event(event, &mut self.retirement),
        }
    }

    fn cancel(&mut self, at: ParamAddress, cancel_time: f64) {
        if let Some((param, retired)) = self.timeline(at) {
            let _ = param.cancel_scheduled_values(cancel_time, retired);
        }
    }

    fn cancel_and_hold(&mut self, at: ParamAddress, cancel_time: f64, realtime: bool) {
        if let Some((param, retired)) = self.timeline(at) {
            let _ = param.cancel_and_hold_at_time(cancel_time, retired);
            if realtime {
                param.count_command();
            }
        }
    }

    fn set_rate(&mut self, at: ParamAddress, rate: AutomationRate) {
        if let Some((param, _)) = self.timeline(at) {
            let _ = param.set_automation_rate(rate);
        }
    }
}

/// The control thread's ends of the rings, and what it knows of the live timelines.
struct Link {
    messages: SpscProducer<Message>,
    events: SpscConsumer<GraphEvent>,
    retired: SpscConsumer<RetiredResource>,
    params: HashMap<NodeId, Vec<EventLedger>>,
    listener: [EventLedger; LISTENER_PARAM_COUNT],
}

impl Link {
    /// Queue `cmd` behind the event storage it may need. A full queue hands it back.
    fn send(&mut self, cmd: GraphCommand, max_events: usize) -> Result<(), GraphCommand> {
        if !self.make_room(2) {
            return Err(cmd);
        }
        if let GraphCommand::AddNode { id, .. } | GraphCommand::RemoveNode { id } = &cmd {
            self.params.remove(id);
        }
        if let Some(at) = event_target(&cmd) {
            if let Some(store) = self.ledger(at).and_then(|ledger| ledger.reserve(max_events)) {
                self.push(Message::EventStore(at, store));
            }
        }
        self.push(Message::Graph(cmd));
        Ok(())
    }

    fn ledger(&mut self, at: ParamAddress) -> Option<&mut EventLedger> {
        match at {
            ParamAddress::Node(node, param) => {
                let ledgers = self.params.entry(node).or_default();
                let param = param.0 as usize;
                if ledgers.len() <= param {
                    ledgers.resize_with(param + 1, EventLedger::default);
                }
                ledgers.get_mut(param)
            }
            ParamAddress::Listener(param) => self.listener.get_mut(param as usize),
        }
    }

    /// Room for `messages` and for the one that leads on to a larger ring. A queue that runs out
    /// grows at once: an idle page has no later tick that could send a backlog.
    fn make_room(&mut self, messages: usize) -> bool {
        if self.messages.free() > messages {
            return true;
        }
        let capacity = self.messages.capacity() * 2;
        if capacity > MAX_COMMAND_RING {
            return false;
        }
        let (tx, rx) = spsc_channel(capacity);
        self.push(Message::Continue(rx));
        self.messages = tx;
        true
    }

    /// [`Self::make_room`] has found the room.
    fn push(&mut self, message: Message) {
        let pushed = self.messages.push(message);
        debug_assert!(pushed.is_ok(), "command ring overfilled");
    }
}

/// Shared lock-free telemetry published by `RealtimeAudioRenderer` and read by JS.
pub struct ContextTelemetry {
    pub rendered_frames: AtomicU64,
    pub sample_rate_bits: AtomicU32,
    pub state: AtomicU8,
    commands_applied: AtomicU64,
    owners_reclaimed: AtomicU64,
    playback: PlaybackTelemetry,
}

/// What the output device saw of a live context, written by the renderer per callback.
#[derive(Default)]
struct PlaybackTelemetry {
    underrun_events: AtomicU32,
    underrun_ns: AtomicU64,
    latency_last_ns: AtomicU64,
    latency_min_ns: AtomicU64,
    latency_max_ns: AtomicU64,
    latency_sum_ns: AtomicU64,
    latency_count: AtomicU64,
}

/// A consistent-enough snapshot of a live context's playback, times in seconds. The latency of a
/// callback is the duration of the block the device asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlaybackStats {
    pub underrun_duration: f64,
    pub underrun_events: u32,
    pub total_duration: f64,
    pub average_latency: f64,
    pub minimum_latency: f64,
    pub maximum_latency: f64,
}

/// A callback later than the audio it was given by more than this left the device dry.
const UNDERRUN_SLACK_NS: u64 = 10_000_000;

impl ContextTelemetry {
    pub fn new(sample_rate: f32, state: AudioContextState) -> Self {
        Self {
            rendered_frames: AtomicU64::new(0),
            sample_rate_bits: AtomicU32::new(sample_rate.to_bits()),
            state: AtomicU8::new(state.to_u8()),
            commands_applied: AtomicU64::new(0),
            owners_reclaimed: AtomicU64::new(0),
            playback: PlaybackTelemetry::default(),
        }
    }

    pub fn rendered_frames(&self) -> u64 {
        self.rendered_frames.load(Ordering::Acquire)
    }

    pub fn sample_rate(&self) -> f32 {
        f32::from_bits(self.sample_rate_bits.load(Ordering::Acquire))
    }

    pub fn current_time(&self) -> f64 {
        self.rendered_frames() as f64 / self.sample_rate() as f64
    }

    pub fn state(&self) -> AudioContextState {
        AudioContextState::from_u8(self.state.load(Ordering::Acquire))
    }

    /// Graph commands the audio thread has applied.
    pub fn commands_applied(&self) -> u64 {
        self.commands_applied.load(Ordering::Acquire)
    }

    /// Heap owners the audio thread displaced that the control thread has freed.
    pub fn owners_reclaimed(&self) -> u64 {
        self.owners_reclaimed.load(Ordering::Relaxed)
    }

    pub fn playback_stats(&self) -> PlaybackStats {
        let p = &self.playback;
        let secs = |ns: &AtomicU64| ns.load(Ordering::Relaxed) as f64 / 1e9;
        let underrun_duration = secs(&p.underrun_ns);
        let count = p.latency_count.load(Ordering::Relaxed);
        PlaybackStats {
            underrun_duration,
            underrun_events: p.underrun_events.load(Ordering::Relaxed),
            total_duration: self.current_time() + underrun_duration,
            // Whole nanoseconds, so the average never rounds past the extremes.
            average_latency: p.latency_sum_ns.load(Ordering::Relaxed).checked_div(count).unwrap_or(0) as f64 / 1e9,
            minimum_latency: secs(&p.latency_min_ns),
            maximum_latency: secs(&p.latency_max_ns),
        }
    }

    /// `AudioPlaybackStats.resetLatency()`: the latest callback is all that remains.
    pub fn reset_latency(&self) {
        let p = &self.playback;
        let last = p.latency_last_ns.load(Ordering::Relaxed);
        for slot in [&p.latency_min_ns, &p.latency_max_ns, &p.latency_sum_ns] {
            slot.store(last, Ordering::Relaxed);
        }
        p.latency_count.store(u64::from(last != 0), Ordering::Relaxed);
    }

    /// Records a callback of `block_ns` that left the device `dry_ns` without audio.
    fn record_callback(&self, block_ns: u64, dry_ns: u64) {
        let p = &self.playback;
        if dry_ns > 0 {
            p.underrun_events.fetch_add(1, Ordering::Relaxed);
            p.underrun_ns.fetch_add(dry_ns, Ordering::Relaxed);
        }
        p.latency_last_ns.store(block_ns, Ordering::Relaxed);
        if p.latency_count.fetch_add(1, Ordering::Relaxed) == 0 {
            p.latency_min_ns.store(block_ns, Ordering::Relaxed);
        } else {
            p.latency_min_ns.fetch_min(block_ns, Ordering::Relaxed);
        }
        p.latency_max_ns.fetch_max(block_ns, Ordering::Relaxed);
        p.latency_sum_ns.fetch_add(block_ns, Ordering::Relaxed);
    }
}

/// JS-thread handle controlling a live [`RealtimeAudioRenderer`] over bounded SPSC channels.
pub struct AudioContextController {
    sample_rate: f32,
    limits: AudioLimits,
    policy: WebAudioPolicy,
    /// Embedding-owned worklet scope, released when the context finishes.
    pub worklet_scope: Option<Box<dyn std::any::Any + Send>>,
    /// Used by the control thread only, also through `&self`.
    link: UiCell<Link>,
    telemetry: Arc<ContextTelemetry>,
    /// Frames in the context's render quantum.
    quantum: usize,
    slot_used: Vec<bool>,
    live_nodes: usize,
    live_connections: usize,
    closed: bool,
}

impl AudioContextController {
    /// Construct a matched `(AudioContextController, RealtimeAudioRenderer)` pair.
    ///
    /// Enforces `policy != WebAudioPolicy::Disabled` so WebAudio stays strictly opt-in.
    pub fn new_pair(
        sample_rate: f32,
        limits: AudioLimits,
        policy: WebAudioPolicy,
    ) -> Result<(Self, RealtimeAudioRenderer), AudioError> {
        Self::new_pair_with_quantum(sample_rate, limits, policy, RENDER_QUANTUM_FRAMES)
    }

    /// [`Self::new_pair`] with a render quantum of `quantum` frames (W3C `renderSizeHint`).
    pub fn new_pair_with_quantum(
        sample_rate: f32,
        limits: AudioLimits,
        policy: WebAudioPolicy,
        quantum: usize,
    ) -> Result<(Self, RealtimeAudioRenderer), AudioError> {
        if policy == WebAudioPolicy::Disabled {
            return Err(AudioError::NotSupported(
                "WebAudio is disabled by runtime opt-in policy".into(),
            ));
        }
        if !sample_rate.is_finite()
            || !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate)
        {
            return Err(AudioError::NotSupported(format!(
                "invalid AudioContext sampleRate {sample_rate}"
            )));
        }
        let (messages_tx, messages_rx) = spsc_channel(COMMAND_RING);
        let (evt_tx, evt_rx) = spsc_channel(limits.max_nodes_per_context.max(1024) * 2);
        // One cancel may hand over every curve a full timeline holds.
        let (retired_tx, retired_rx) =
            spsc_channel((limits.max_nodes_per_context.max(1024) * 2).max(limits.max_automation_events + 2));
        let telemetry = Arc::new(ContextTelemetry::new(
            sample_rate,
            AudioContextState::Suspended,
        ));
        let mut graph = AudioGraph::new(sample_rate, 2, limits, Some(evt_tx), Some(retired_tx));
        graph.set_quantum(quantum);

        let cap = limits.max_nodes_per_context.max(2);
        let mut slot_used = vec![false; cap];
        slot_used[0] = true; // NodeId::DESTINATION

        let controller = Self {
            worklet_scope: None,
            sample_rate,
            limits,
            policy,
            link: UiCell::new(Link {
                messages: messages_tx,
                events: evt_rx,
                retired: retired_rx,
                params: HashMap::new(),
                listener: Default::default(),
            }),
            telemetry: Arc::clone(&telemetry),
            quantum: quantum.max(1),
            slot_used,
            live_nodes: 1,
            live_connections: 0,
            closed: false,
        };
        let renderer = RealtimeAudioRenderer::new(graph, messages_rx, telemetry);
        Ok((controller, renderer))
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    pub fn limits(&self) -> &AudioLimits {
        &self.limits
    }

    pub fn policy(&self) -> WebAudioPolicy {
        self.policy
    }

    pub fn telemetry(&self) -> &Arc<ContextTelemetry> {
        &self.telemetry
    }

    pub fn current_time(&self) -> f64 {
        self.telemetry.current_time()
    }

    pub fn state(&self) -> AudioContextState {
        self.telemetry.state()
    }

    /// Reclaim any heap objects retired by the audio thread (call on API calls and frame ticks).
    pub fn drain_retired(&self) -> usize {
        let mut count = 0;
        while let Some(owner) = self.link.with(|link| link.retired.pop()) {
            drop(owner);
            count += 1;
        }
        self.telemetry.owners_reclaimed.fetch_add(count as u64, Ordering::Relaxed);
        count
    }

    /// Pop the next asynchronous event from the audio thread.
    pub fn poll_event(&self) -> Option<GraphEvent> {
        self.link.with(|link| link.events.pop())
    }

    /// Enqueue a raw [`GraphCommand`]. Drains retired resources first.
    pub fn send(&self, cmd: GraphCommand) -> Result<(), AudioError> {
        self.drain_retired();
        if let GraphCommand::SetOscillatorType { osc_type, .. } = cmd {
            PeriodicWaveData::prepare(osc_type);
        }
        let max_events = self.limits.max_automation_events;
        self.link
            .with(|link| link.send(cmd, max_events))
            .map_err(|_| AudioError::QuotaExceeded("WebAudio command queue full".into()))
    }

    /// Pre-allocate a node on the JS thread (enforcing node & parameter quotas) and send it to the graph.
    pub fn create_node(&mut self, spec: NodeSpec) -> Result<NodeId, AudioError> {
        self.drain_retired();
        if self.closed {
            return Err(AudioError::InvalidState("AudioContext is closed".into()));
        }
        if self.live_nodes >= self.limits.max_nodes_per_context {
            return Err(AudioError::QuotaExceeded(format!(
                "max nodes per context ({}) exceeded",
                self.limits.max_nodes_per_context
            )));
        }
        let slot = self
            .slot_used
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, &used)| !used)
            .map(|(i, _)| i)
            .ok_or_else(|| AudioError::QuotaExceeded("no free node slots".into()))?;
        let id = NodeId(slot as u32);
        let node = Box::new(GraphNode::from_spec(id, spec, self.sample_rate, &self.limits, self.quantum)?);
        self.send(GraphCommand::AddNode { id, node })?;
        self.slot_used[slot] = true;
        self.live_nodes += 1;
        Ok(id)
    }

    /// Remove a previously created node and release its slot.
    pub fn remove_node(&mut self, id: NodeId) -> Result<(), AudioError> {
        let slot = id.0 as usize;
        if slot == 0 || slot >= self.slot_used.len() || !self.slot_used[slot] {
            return Ok(());
        }
        self.send(GraphCommand::RemoveNode { id })?;
        self.slot_used[slot] = false;
        self.live_nodes = self.live_nodes.saturating_sub(1);
        Ok(())
    }

    pub fn connect(&mut self, edge: GraphEdge) -> Result<(), AudioError> {
        if self.live_connections >= self.limits.max_connections_per_context {
            return Err(AudioError::QuotaExceeded(format!(
                "max connections per context ({}) exceeded",
                self.limits.max_connections_per_context
            )));
        }
        self.send(GraphCommand::Connect(edge))?;
        self.live_connections += 1;
        Ok(())
    }

    pub fn disconnect(&mut self, edge: GraphEdge) -> Result<(), AudioError> {
        self.send(GraphCommand::Disconnect(edge))?;
        self.live_connections = self.live_connections.saturating_sub(1);
        Ok(())
    }

    pub fn set_running(&self, running: bool) -> Result<(), AudioError> {
        if self.closed {
            return Err(AudioError::InvalidState("AudioContext is closed".into()));
        }
        self.send(GraphCommand::SetRunning(running))
    }

    pub fn close(&mut self) -> Result<(), AudioError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.worklet_scope.take();
        self.telemetry
            .state
            .store(AudioContextState::Closed.to_u8(), Ordering::Release);
        let _ = self.send(GraphCommand::Close);
        Ok(())
    }
}

/// Real-time audio-thread renderer with a 128-sample residual FIFO and device-rate linear resampler.
pub struct RealtimeAudioRenderer {
    graph: AudioGraph,
    messages: SpscConsumer<Message>,
    /// Waits for room to hand over what it displaces.
    held: Option<Message>,
    applied: u64,
    telemetry: Arc<ContextTelemetry>,
    running: bool,
    closed: bool,
    res_l: [f32; RENDER_QUANTUM_FRAMES],
    res_r: [f32; RENDER_QUANTUM_FRAMES],
    res_read: usize,
    res_len: usize,
    // Linear resampler state when OS device_sample_rate != context sample_rate:
    resamp_phase: f64,
    prev_l: f32,
    prev_r: f32,
    curr_l: f32,
    curr_r: f32,
    resamp_primed: bool,
    /// When the audio already handed to the device runs out; 0 while not running.
    fed_until_ns: u64,
}

impl RealtimeAudioRenderer {
    fn new(
        graph: AudioGraph,
        messages: SpscConsumer<Message>,
        telemetry: Arc<ContextTelemetry>,
    ) -> Self {
        Self {
            graph,
            messages,
            held: None,
            applied: 0,
            telemetry,
            running: false,
            closed: false,
            res_l: [0.0; RENDER_QUANTUM_FRAMES],
            res_r: [0.0; RENDER_QUANTUM_FRAMES],
            res_read: 0,
            res_len: 0,
            resamp_phase: 0.0,
            prev_l: 0.0,
            prev_r: 0.0,
            curr_l: 0.0,
            curr_r: 0.0,
            resamp_primed: false,
            fed_until_ns: 0,
        }
    }

    pub fn is_running(&self) -> bool {
        self.running && !self.closed
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    fn drain_commands(&mut self) {
        // The controller says so itself, and what it still had queued no longer matters.
        if self.telemetry.state() == AudioContextState::Closed {
            self.close();
            return;
        }
        let before = self.applied;
        let budget = self.graph.limits().max_commands_per_quantum;
        for _ in 0..budget {
            let Some(message) = self.held.take().or_else(|| self.messages.pop()) else {
                break;
            };
            if self.graph.retirement.room() < self.displaces(&message) {
                // The control thread has yet to take what earlier changes displaced.
                self.held = Some(message);
                break;
            }
            match message {
                Message::Graph(cmd) => {
                    self.apply_command(cmd);
                    self.applied += 1;
                }
                Message::EventStore(at, store) => {
                    let spent = match self.graph.timeline(at) {
                        Some((param, _)) => param.adopt(store),
                        None => store,
                    };
                    self.graph.retirement.retire(RetiredResource::Events(spent));
                }
                Message::Continue(next) => {
                    let spent = std::mem::replace(&mut self.messages, next);
                    self.graph.retirement.retire(RetiredResource::Commands(SpentQueue { _messages: spent }));
                }
            }
        }
        if self.applied != before {
            self.telemetry.commands_applied.store(self.applied, Ordering::Release);
        }
    }

    /// The most heap owners applying `message` hands over.
    fn displaces(&mut self, message: &Message) -> usize {
        let cancelled = match *message {
            Message::Graph(GraphCommand::ParamCancel { node, param, .. })
            | Message::Graph(GraphCommand::ParamCancelAndHold { node, param, .. })
            | Message::Graph(GraphCommand::ParamSchedule {
                node,
                param,
                event: ParamEvent::CancelAndHold { .. },
            }) => ParamAddress::Node(node, param),
            Message::Graph(GraphCommand::ListenerParamCancel { param, .. })
            | Message::Graph(GraphCommand::ListenerParamCancelAndHold { param, .. })
            | Message::Graph(GraphCommand::ListenerParamSchedule {
                param,
                event: ParamEvent::CancelAndHold { .. },
            }) => ParamAddress::Listener(param),
            _ => return 1,
        };
        1 + self.graph.timeline(cancelled).map_or(0, |(param, _)| param.curve_count())
    }

    fn close(&mut self) {
        self.running = false;
        self.closed = true;
        self.telemetry.state.store(AudioContextState::Closed.to_u8(), Ordering::Release);
    }

    fn apply_command(&mut self, cmd: GraphCommand) {
        match cmd {
            GraphCommand::SetRunning(r) => {
                self.running = r;
                let st = if r {
                    AudioContextState::Running
                } else {
                    AudioContextState::Suspended
                };
                // The controller may have closed the context since.
                let _ = self.telemetry.state.try_update(Ordering::AcqRel, Ordering::Acquire, |now| {
                    (now != AudioContextState::Closed.to_u8()).then_some(st.to_u8())
                });
            }
            GraphCommand::Close => self.close(),
            cmd => self.graph.apply_command(cmd, true),
        }
    }

    #[inline]
    fn next_context_sample(&mut self) -> (f32, f32) {
        if self.res_read >= self.res_len {
            self.drain_commands();
            if self.closed || !self.running {
                return (0.0, 0.0);
            }
            self.res_len = self
                .graph
                .render_quantum_stereo(&mut self.res_l, &mut self.res_r);
            self.res_read = 0;
        }
        let i = self.res_read;
        self.res_read += 1;
        (self.res_l[i], self.res_r[i])
    }

    /// Mix rendered stereo audio additively into `(out_left, out_right)` for any OS callback length.
    ///
    /// Returns `false` once the context has closed (signalling the host mixer to deactivate the slot
    /// without dropping this renderer on the audio thread).
    pub fn render_add(
        &mut self,
        device_sample_rate: u32,
        host_time_ns: u64,
        out_left: &mut [f32],
        out_right: &mut [f32],
    ) -> bool {
        self.drain_commands();
        if self.closed {
            return false;
        }
        if !self.running {
            self.fed_until_ns = 0;
            return true;
        }

        let frames = out_left.len().min(out_right.len());
        let block_ns = frames as u64 * 1_000_000_000 / u64::from(device_sample_rate.max(1));
        let late_ns = host_time_ns.saturating_sub(self.fed_until_ns);
        let dry = self.fed_until_ns != 0 && late_ns > UNDERRUN_SLACK_NS.max(block_ns);
        self.telemetry.record_callback(block_ns, if dry { late_ns } else { 0 });
        self.fed_until_ns = self.fed_until_ns.max(host_time_ns) + block_ns;
        let ctx_sr = self.graph.sample_rate() as f64;
        let dev_sr = (device_sample_rate.max(1)) as f64;

        if (ctx_sr - dev_sr).abs() < 1.0 {
            let mut written = 0usize;
            while written < frames {
                if self.res_read >= self.res_len {
                    self.drain_commands();
                    if self.closed || !self.running {
                        break;
                    }
                    self.res_len = self
                        .graph
                        .render_quantum_stereo(&mut self.res_l, &mut self.res_r);
                    self.res_read = 0;
                }
                let avail = self.res_len - self.res_read;
                let take = (frames - written).min(avail);
                for k in 0..take {
                    out_left[written + k] += sanitize_sample(self.res_l[self.res_read + k]);
                    out_right[written + k] += sanitize_sample(self.res_r[self.res_read + k]);
                }
                self.res_read += take;
                written += take;
            }
        } else {
            let step = ctx_sr / dev_sr;
            for i in 0..frames {
                if !self.resamp_primed {
                    let (l, r) = self.next_context_sample();
                    self.curr_l = l;
                    self.curr_r = r;
                    self.resamp_primed = true;
                }
                while self.resamp_phase >= 1.0 {
                    self.prev_l = self.curr_l;
                    self.prev_r = self.curr_r;
                    let (l, r) = self.next_context_sample();
                    self.curr_l = l;
                    self.curr_r = r;
                    self.resamp_phase -= 1.0;
                }
                let f = self.resamp_phase as f32;
                let l = self.prev_l + (self.curr_l - self.prev_l) * f;
                let r = self.prev_r + (self.curr_r - self.prev_r) * f;
                out_left[i] += sanitize_sample(l);
                out_right[i] += sanitize_sample(r);
                self.resamp_phase += step;
            }
        }

        self.telemetry
            .rendered_frames
            .store(self.graph.current_frame(), Ordering::Release);
        !self.closed
    }
}
