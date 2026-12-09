//! Realtime & offline WebAudio execution engines:
//! - `GraphCommand`, `GraphEvent`, `RetiredResource`, `ContextTelemetry`
//! - `AudioContextController` (JS-thread controller with synchronous quota enforcement)
//! - `RealtimeAudioRenderer` (audio-thread 128-sample residual FIFO + linear DAC resampler)
//! - `OfflineRenderEngine` (deterministic quantum-stepped renderer with `suspend(t)`/`resume()`)

use crate::buffer::{
    sanitize_sample, AudioBufferData, ChannelCountMode, ChannelInterpretation,
};
use crate::graph::{AudioGraph, GraphEdge, GraphNode, NodeId, NodeKind, NodeSpec, ParamIndex};
use crate::nodes_convolver::ConvolverIr;
use crate::nodes_filter::BiquadFilterType;
use crate::nodes_fx::OverSampleType;
use crate::nodes_source::{OscillatorType, PeriodicWaveData};
use crate::nodes_spatial::PannerConfig;
use crate::param::{AutomationRate, ParamEvent};
use crate::spsc::{spsc_channel, SpscConsumer, SpscProducer};
use crate::{
    AudioContextState, AudioError, AudioLimits, WebAudioPolicy, MAX_SAMPLE_RATE,
    MIN_SAMPLE_RATE, RENDER_QUANTUM_FRAMES,
};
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

/// Heap-owning resources sent back to the JS thread so the audio thread never calls `drop`.
pub enum RetiredResource {
    Node(Box<GraphNode>),
    Buffer(Arc<AudioBufferData>),
    Curve(Arc<[f32]>),
    Wave(Arc<PeriodicWaveData>),
    ConvolverIr(Box<ConvolverIr>),
}

/// Shared lock-free telemetry published by `RealtimeAudioRenderer` and read by JS.
pub struct ContextTelemetry {
    pub rendered_frames: AtomicU64,
    pub sample_rate_bits: AtomicU32,
    pub state: AtomicU8,
}

impl ContextTelemetry {
    pub fn new(sample_rate: f32, state: AudioContextState) -> Self {
        Self {
            rendered_frames: AtomicU64::new(0),
            sample_rate_bits: AtomicU32::new(sample_rate.to_bits()),
            state: AtomicU8::new(state.to_u8()),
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
}

/// JS-thread handle controlling a live [`RealtimeAudioRenderer`] over bounded SPSC channels.
pub struct AudioContextController {
    sample_rate: f32,
    limits: AudioLimits,
    policy: WebAudioPolicy,
    /// Embedding-owned worklet scope, released when the context finishes.
    pub worklet_scope: Option<Box<dyn std::any::Any + Send>>,
    cmd_tx: SpscProducer<GraphCommand>,
    evt_rx: SpscConsumer<GraphEvent>,
    retired_rx: SpscConsumer<RetiredResource>,
    telemetry: Arc<ContextTelemetry>,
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
        let (cmd_tx, cmd_rx) = spsc_channel(4096);
        let (evt_tx, evt_rx) = spsc_channel(limits.max_nodes_per_context.max(1024) * 2);
        let (retired_tx, retired_rx) = spsc_channel(limits.max_nodes_per_context.max(1024) * 2);
        let telemetry = Arc::new(ContextTelemetry::new(
            sample_rate,
            AudioContextState::Suspended,
        ));
        let graph = AudioGraph::new(sample_rate, 2, limits, Some(evt_tx), Some(retired_tx));

        let cap = limits.max_nodes_per_context.max(2);
        let mut slot_used = vec![false; cap];
        slot_used[0] = true; // NodeId::DESTINATION

        let controller = Self {
            worklet_scope: None,
            sample_rate,
            limits,
            policy,
            cmd_tx,
            evt_rx,
            retired_rx,
            telemetry: Arc::clone(&telemetry),
            slot_used,
            live_nodes: 1,
            live_connections: 0,
            closed: false,
        };
        let renderer = RealtimeAudioRenderer::new(graph, cmd_rx, telemetry);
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
        while self.retired_rx.pop().is_some() {
            count += 1;
        }
        count
    }

    /// Pop the next asynchronous event from the audio thread.
    pub fn poll_event(&self) -> Option<GraphEvent> {
        self.evt_rx.pop()
    }

    /// Enqueue a raw [`GraphCommand`]. Drains retired resources first.
    pub fn send(&self, cmd: GraphCommand) -> Result<(), AudioError> {
        self.drain_retired();
        self.cmd_tx
            .push(cmd)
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
        let node = Box::new(GraphNode::from_spec(id, spec, self.sample_rate, &self.limits)?);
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
    cmd_rx: SpscConsumer<GraphCommand>,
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
}

impl RealtimeAudioRenderer {
    fn new(
        graph: AudioGraph,
        cmd_rx: SpscConsumer<GraphCommand>,
        telemetry: Arc<ContextTelemetry>,
    ) -> Self {
        Self {
            graph,
            cmd_rx,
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
        }
    }

    pub fn is_running(&self) -> bool {
        self.running && !self.closed
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    fn drain_commands(&mut self) {
        let budget = self.graph.limits().max_commands_per_quantum;
        for _ in 0..budget {
            let Some(cmd) = self.cmd_rx.pop() else {
                break;
            };
            self.apply_command(cmd);
        }
    }

    fn apply_command(&mut self, cmd: GraphCommand) {
        let now = self.graph.current_time();
        match cmd {
            GraphCommand::AddNode { id, node } => {
                let _ = self.graph.insert_preallocated_node(id, node);
            }
            GraphCommand::RemoveNode { id } => self.graph.remove_node(id),
            GraphCommand::Connect(edge) => {
                let _ = self.graph.connect(edge);
            }
            GraphCommand::Disconnect(edge) => {
                self.graph.disconnect_edge(edge);
            }
            GraphCommand::DisconnectAllFrom {
                src_node,
                src_output,
            } => self.graph.disconnect_all_from(src_node, src_output),
            GraphCommand::SetChannelConfig {
                node,
                channel_count,
                mode,
                interpretation,
            } => {
                if let Some(nd) = self.graph.node_mut(node) {
                    let _ = nd.set_channel_config(channel_count, mode, interpretation);
                }
            }
            GraphCommand::ParamSetValue { node, param, value } => {
                if let Some(nd) = self.graph.node_mut(node) {
                    if let Some(p) = nd.kind.param_mut(param) {
                        p.set_value(value);
                    }
                }
            }
            GraphCommand::ParamSchedule { node, param, event } => {
                if let Some(nd) = self.graph.node_mut(node) {
                    if let Some(p) = nd.kind.param_mut(param) {
                        let _ = p.schedule_event(event, now);
                    }
                }
            }
            GraphCommand::ParamCancel {
                node,
                param,
                cancel_time,
            } => {
                let mut retired_curves = Vec::new();
                if let Some(nd) = self.graph.node_mut(node) {
                    if let Some(p) = nd.kind.param_mut(param) {
                        let _ = p.cancel_scheduled_values(cancel_time, &mut |c| {
                            retired_curves.push(c);
                        });
                    }
                }
                for c in retired_curves {
                    self.graph.retire(RetiredResource::Curve(c));
                }
            }
            GraphCommand::ParamCancelAndHold {
                node,
                param,
                cancel_time,
            } => {
                let mut retired_curves = Vec::new();
                if let Some(nd) = self.graph.node_mut(node) {
                    if let Some(p) = nd.kind.param_mut(param) {
                        let _ = p.cancel_and_hold_at_time(cancel_time, &mut |c| {
                            retired_curves.push(c);
                        });
                    }
                }
                for c in retired_curves {
                    self.graph.retire(RetiredResource::Curve(c));
                }
            }
            GraphCommand::ParamSetRate { node, param, rate } => {
                if let Some(nd) = self.graph.node_mut(node) {
                    if let Some(p) = nd.kind.param_mut(param) {
                        let _ = p.set_automation_rate(rate);
                    }
                }
            }
            GraphCommand::ListenerParamSet { param, value } => {
                if let Some(p) = self.graph.listener.param_mut(param) {
                    p.set_value(value);
                }
            }
            GraphCommand::ListenerParamSetRate { param, rate } => {
                if let Some(p) = self.graph.listener.param_mut(param) {
                    let _ = p.set_automation_rate(rate);
                }
            }
            GraphCommand::ListenerParamSchedule { param, event } => {
                if let Some(p) = self.graph.listener.param_mut(param) {
                    let _ = p.schedule_event(event, now);
                }
            }
            GraphCommand::ListenerParamCancel { param, cancel_time } => {
                let mut retired = Vec::new();
                if let Some(p) = self.graph.listener.param_mut(param) {
                    let _ = p.cancel_scheduled_values(cancel_time, &mut |c| retired.push(c));
                }
                for c in retired {
                    self.graph.retire(RetiredResource::Curve(c));
                }
            }
            GraphCommand::ListenerParamCancelAndHold { param, cancel_time } => {
                let mut retired = Vec::new();
                if let Some(p) = self.graph.listener.param_mut(param) {
                    let _ = p.cancel_and_hold_at_time(cancel_time, &mut |c| retired.push(c));
                }
                for c in retired {
                    self.graph.retire(RetiredResource::Curve(c));
                }
            }
            GraphCommand::SourceStart {
                node,
                when,
                offset,
                duration,
            } => {
                if let Some(nd) = self.graph.node_mut(node) {
                    match &mut nd.kind {
                        NodeKind::Oscillator(o) => {
                            let _ = o.start(when);
                        }
                        NodeKind::AudioBufferSource(b) => {
                            let _ = b.start(when, offset, duration);
                        }
                        NodeKind::ConstantSource(c) => {
                            let _ = c.start(when);
                        }
                        _ => {}
                    }
                }
                self.graph.mark_topology_dirty();
            }
            GraphCommand::SourceStop { node, when } => {
                if let Some(nd) = self.graph.node_mut(node) {
                    match &mut nd.kind {
                        NodeKind::Oscillator(o) => {
                            let _ = o.stop(when);
                        }
                        NodeKind::AudioBufferSource(b) => {
                            let _ = b.stop(when);
                        }
                        NodeKind::ConstantSource(c) => {
                            let _ = c.stop(when);
                        }
                        _ => {}
                    }
                }
            }
            GraphCommand::SetOscillatorType { node, osc_type } => {
                if let Some(nd) = self.graph.node_mut(node) {
                    if let NodeKind::Oscillator(o) = &mut nd.kind {
                        let _ = o.set_type(osc_type);
                    }
                }
            }
            GraphCommand::SetOscillatorWave { node, wave } => {
                let mut old = None;
                if let Some(nd) = self.graph.node_mut(node) {
                    if let NodeKind::Oscillator(o) = &mut nd.kind {
                        old = o.set_periodic_wave(wave);
                    }
                }
                if let Some(w) = old {
                    self.graph.retire(RetiredResource::Wave(w));
                }
            }
            GraphCommand::SetBufferSourceBuffer { node, buffer } => {
                let mut old = None;
                if let Some(nd) = self.graph.node_mut(node) {
                    if let NodeKind::AudioBufferSource(b) = &mut nd.kind {
                        if let Ok(prev) = b.set_buffer(buffer) {
                            old = prev;
                        }
                    }
                }
                if let Some(b) = old {
                    self.graph.retire(RetiredResource::Buffer(b));
                }
            }
            GraphCommand::SetBufferSourceLoop {
                node,
                loop_enabled,
                loop_start,
                loop_end,
            } => {
                if let Some(nd) = self.graph.node_mut(node) {
                    if let NodeKind::AudioBufferSource(b) = &mut nd.kind {
                        b.loop_enabled = loop_enabled;
                        b.loop_start = loop_start;
                        b.loop_end = loop_end;
                    }
                }
            }
            GraphCommand::SetBiquadType { node, filter_type } => {
                if let Some(nd) = self.graph.node_mut(node) {
                    if let NodeKind::BiquadFilter(f) = &mut nd.kind {
                        f.filter_type = filter_type;
                    }
                }
            }
            GraphCommand::SetPannerConfig { node, config } => {
                if let Some(nd) = self.graph.node_mut(node) {
                    if let NodeKind::Panner(p) = &mut nd.kind {
                        let _ = p.set_config(config);
                    }
                }
            }
            GraphCommand::SetWaveShaperCurve { node, curve } => {
                let max_len = self.graph.limits().max_waveshaper_curve_len;
                let mut old = None;
                if let Some(nd) = self.graph.node_mut(node) {
                    if let NodeKind::WaveShaper(ws) = &mut nd.kind {
                        if let Ok(prev) = ws.set_curve(curve, max_len) {
                            old = prev;
                        }
                    }
                }
                if let Some(c) = old {
                    self.graph.retire(RetiredResource::Curve(c));
                }
            }
            GraphCommand::SetWaveShaperOversample { node, oversample } => {
                if let Some(nd) = self.graph.node_mut(node) {
                    if let NodeKind::WaveShaper(ws) = &mut nd.kind {
                        ws.oversample = oversample;
                    }
                }
            }
            GraphCommand::SetConvolverIr { node, ir } => {
                let mut old = None;
                if let Some(nd) = self.graph.node_mut(node) {
                    if let NodeKind::Convolver(cv) = &mut nd.kind {
                        old = cv.set_ir(ir);
                    }
                }
                if let Some(prev) = old {
                    self.graph.retire(RetiredResource::ConvolverIr(prev));
                }
            }
            GraphCommand::SetRunning(r) => {
                if !self.closed {
                    self.running = r;
                    let st = if r {
                        AudioContextState::Running
                    } else {
                        AudioContextState::Suspended
                    };
                    self.telemetry.state.store(st.to_u8(), Ordering::Release);
                }
            }
            GraphCommand::Close => {
                self.running = false;
                self.closed = true;
                self.telemetry
                    .state
                    .store(AudioContextState::Closed.to_u8(), Ordering::Release);
            }
        }
    }

    #[inline]
    fn next_context_sample(&mut self) -> (f32, f32) {
        if self.res_read >= self.res_len {
            self.drain_commands();
            if self.closed || !self.running {
                return (0.0, 0.0);
            }
            self.graph
                .render_quantum_stereo(&mut self.res_l, &mut self.res_r);
            self.res_read = 0;
            self.res_len = RENDER_QUANTUM_FRAMES;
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
        _host_time_ns: u64,
        out_left: &mut [f32],
        out_right: &mut [f32],
    ) -> bool {
        self.drain_commands();
        if self.closed {
            return false;
        }
        if !self.running {
            return true;
        }

        let frames = out_left.len().min(out_right.len());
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
                    self.graph
                        .render_quantum_stereo(&mut self.res_l, &mut self.res_r);
                    self.res_read = 0;
                    self.res_len = RENDER_QUANTUM_FRAMES;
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
