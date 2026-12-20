//! Render-quantum `AudioGraph` with iterative Tarjan SCC cycle detection,
//! zero-delay feedback muting, cycle-breaking `DelayNode` scheduling, and Kahn topological eval.

use crate::buffer::{compute_channel_count, flush_denormals, AudioBus};
use crate::engine::GraphEvent;
use crate::nodes_spatial::{AudioListenerState, LISTENER_PARAM_COUNT};
use crate::graph_topology::{self, TopologyScratch};
use crate::param::AudioParamState;
use crate::retire::{RetiredResource, Retirement};
use crate::spsc::SpscProducer;
use crate::{AudioError, AudioLimits, Refusal, MAX_CHANNELS, RENDER_QUANTUM_FRAMES};
use std::collections::VecDeque;

pub use crate::graph_node::{
    EdgeTarget, GraphEdge, GraphNode, NodeId, NodeKind, NodeSpec, ParamIndex, Tail,
};

/// Where an `AudioParam` lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParamAddress {
    Node(NodeId, ParamIndex),
    Listener(u8),
}

/// Complete pull-evaluated W3C audio graph. It renders in blocks of at most 128 frames; a
/// render quantum of another size is one or more blocks.
pub struct AudioGraph {
    sample_rate: f32,
    limits: AudioLimits,
    current_frame: u64,
    /// Frames in the context's render quantum.
    quantum: usize,
    nodes: Vec<Option<Box<GraphNode>>>,
    live_node_count: usize,
    edges: Vec<GraphEdge>,
    pub listener: AudioListenerState,
    topology_dirty: bool,
    scratch: TopologyScratch,
    event_tx: Option<SpscProducer<GraphEvent>>,
    pub(crate) retirement: Retirement,
    pending_events: VecDeque<GraphEvent>,
    offline_events: Vec<GraphEvent>,
    // Reused for the input ports of the node currently being mixed.
    input_channel_counts: [usize; u8::MAX as usize],
    // Pre-allocated stereo/multichannel destination output mix scratch:
    dest_mix_bus: AudioBus,
}

impl AudioGraph {
    pub fn new(
        sample_rate: f32,
        dest_channels: usize,
        limits: AudioLimits,
        event_tx: Option<SpscProducer<GraphEvent>>,
        retired_tx: Option<SpscProducer<RetiredResource>>,
    ) -> Self {
        let cap = limits.max_nodes_per_context.max(2);
        let mut nodes = Vec::with_capacity(cap);
        for _ in 0..cap {
            nodes.push(None);
        }
        nodes[0] = Some(Box::new(GraphNode::new_destination(dest_channels)));
        let max_edges = limits.max_connections_per_context.max(16);
        let listener = AudioListenerState::new(limits.max_automation_events);
        Self {
            sample_rate,
            limits,
            current_frame: 0,
            quantum: RENDER_QUANTUM_FRAMES,
            nodes,
            live_node_count: 1,
            edges: Vec::with_capacity(max_edges),
            listener,
            topology_dirty: true,
            scratch: TopologyScratch::new(cap, max_edges),
            event_tx,
            retirement: Retirement::new(retired_tx),
            pending_events: VecDeque::with_capacity(cap),
            offline_events: Vec::new(),
            input_channel_counts: [0; u8::MAX as usize],
            dest_mix_bus: AudioBus::new(dest_channels.clamp(1, MAX_CHANNELS), dest_channels.clamp(1, MAX_CHANNELS)),
        }
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    pub fn limits(&self) -> &AudioLimits {
        &self.limits
    }

    pub fn current_frame(&self) -> u64 {
        self.current_frame
    }

    pub fn current_time(&self) -> f64 {
        self.current_frame as f64 / self.sample_rate as f64
    }

    pub fn live_node_count(&self) -> usize {
        self.live_node_count
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    pub fn node(&self, id: NodeId) -> Option<&GraphNode> {
        self.nodes.get(id.0 as usize).and_then(|s| s.as_deref())
    }

    pub fn node_mut(&mut self, id: NodeId) -> Option<&mut GraphNode> {
        self.nodes.get_mut(id.0 as usize).and_then(|s| s.as_deref_mut())
    }

    pub fn quantum(&self) -> usize {
        self.quantum
    }

    /// Set the context's render quantum. Call before adding nodes or rendering.
    pub fn set_quantum(&mut self, frames: usize) {
        self.quantum = frames.max(1);
        for index in 0..LISTENER_PARAM_COUNT as u8 {
            if let Some(param) = self.listener.param_mut(index) {
                param.set_quantum(self.quantum);
            }
        }
    }

    /// Frames the next [`Self::render_quantum`] call renders.
    pub fn next_block_frames(&self) -> usize {
        let left = self.quantum as u64 - self.current_frame % self.quantum as u64;
        left.min(RENDER_QUANTUM_FRAMES as u64) as usize
    }

    /// Release processors on the offline caller after the final quantum.
    /// Keep the parameter timelines readable through surviving AudioParam wrappers.
    pub(crate) fn finish_offline_worklets(&mut self) {
        for node in self.nodes.iter_mut().flatten() {
            if let NodeKind::Worklet(w) = &mut node.kind { w.finish_offline(); }
        }
    }

    /// Take accumulated events (for offline/direct mode when `event_tx` is `None`).
    pub fn drain_offline_events(&mut self) -> Vec<GraphEvent> {
        std::mem::take(&mut self.offline_events)
    }

    /// Allocate and insert a node directly (convenient for `OfflineRenderEngine` & tests).
    pub fn add_node(&mut self, spec: NodeSpec) -> Result<NodeId, AudioError> {
        if self.live_node_count >= self.limits.max_nodes_per_context {
            return Err(AudioError::QuotaExceeded(format!(
                "max nodes per context ({}) exceeded",
                self.limits.max_nodes_per_context
            )));
        }
        let slot = self
            .nodes
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, s)| s.is_none())
            .map(|(i, _)| i)
            .ok_or_else(|| AudioError::QuotaExceeded("no free node slots".into()))?;
        let id = NodeId(slot as u32);
        let node = Box::new(GraphNode::from_spec(id, spec, self.sample_rate, &self.limits, self.quantum)?);
        self.insert_preallocated_node(id, node)?;
        Ok(id)
    }

    /// Insert a pre-allocated node at `id` without allocating on the audio thread.
    pub fn insert_preallocated_node(
        &mut self,
        id: NodeId,
        node: Box<GraphNode>,
    ) -> Result<(), Refusal> {
        let idx = id.0 as usize;
        if idx == 0 || idx >= self.nodes.len() {
            self.retirement.retire(RetiredResource::Node(node));
            return Err(Refusal::QuotaExceeded("node slots", self.nodes.len()));
        }
        if let Some(old) = self.nodes[idx].replace(node) {
            self.retirement.retire(RetiredResource::Node(old));
        } else {
            self.live_node_count += 1;
        }
        self.topology_dirty = true;
        Ok(())
    }

    /// Remove a node and all incident edges, retiring its storage off the audio thread.
    pub fn remove_node(&mut self, id: NodeId) {
        let idx = id.0 as usize;
        if idx == 0 || idx >= self.nodes.len() {
            return;
        }
        if let Some(old) = self.nodes[idx].take() {
            self.live_node_count = self.live_node_count.saturating_sub(1);
            self.edges.retain(|edge| {
                edge.src_node != id && graph_topology::edge_dst_node(edge.target) != Some(id)
            });
            self.retirement.retire(RetiredResource::Node(old));
            self.topology_dirty = true;
        }
    }

    /// Connect `(src_node, src_output)` to an input port or `AudioParam`. Duplicate edges are no-ops.
    pub fn connect(&mut self, edge: GraphEdge) -> Result<(), AudioError> {
        Ok(self.link(edge)?)
    }

    /// [`Self::connect`] on the audio thread.
    pub(crate) fn link(&mut self, edge: GraphEdge) -> Result<(), Refusal> {
        let src = self
            .node(edge.src_node)
            .ok_or(Refusal::InvalidAccess("source node does not exist"))?;
        if (edge.src_output as usize) >= src.kind.num_outputs() {
            return Err(Refusal::IndexSize("output", edge.src_output as usize));
        }
        match edge.target {
            EdgeTarget::NodeInput { node, input } => {
                let dst = self
                    .node(node)
                    .ok_or(Refusal::InvalidAccess("destination node missing"))?;
                if (input as usize) >= dst.kind.num_inputs() {
                    return Err(Refusal::IndexSize("input", input as usize));
                }
            }
            EdgeTarget::Param { node, param } => {
                let dst = self
                    .node(node)
                    .ok_or(Refusal::InvalidAccess("destination node missing"))?;
                if (param.0 as usize) >= dst.kind.num_params() {
                    return Err(Refusal::IndexSize("param", param.0 as usize));
                }
            }
            EdgeTarget::Listener { param } => {
                if param.0 as usize >= LISTENER_PARAM_COUNT {
                    return Err(Refusal::IndexSize("listener param", param.0 as usize));
                }
            }
        }
        if self.edges.contains(&edge) {
            return Ok(());
        }
        let max_edges = self.limits.max_connections_per_context;
        if self.edges.len() >= max_edges {
            return Err(Refusal::QuotaExceeded("max connections per context", max_edges));
        }
        self.edges.push(edge);
        self.topology_dirty = true;
        Ok(())
    }

    /// Disconnect a specific edge.
    pub fn disconnect_edge(&mut self, edge: GraphEdge) -> bool {
        let before = self.edges.len();
        self.edges.retain(|e| *e != edge);
        let changed = self.edges.len() != before;
        if changed {
            self.topology_dirty = true;
        }
        changed
    }

    /// Disconnect all outgoing edges from `src_node` (optionally filtered by `src_output`).
    pub fn disconnect_all_from(&mut self, src_node: NodeId, src_output: Option<u8>) {
        let before = self.edges.len();
        self.edges.retain(|e| {
            e.src_node != src_node || src_output.is_some_and(|o| e.src_output != o)
        });
        if self.edges.len() != before {
            self.topology_dirty = true;
        }
    }

    pub fn mark_topology_dirty(&mut self) {
        self.topology_dirty = true;
    }

    /// The timeline at `address`, with the way out for the curves it is done with.
    pub(crate) fn timeline(&mut self, address: ParamAddress) -> Option<(&mut AudioParamState, &mut Retirement)> {
        let param = match address {
            ParamAddress::Node(node, param) => {
                self.nodes.get_mut(node.0 as usize)?.as_deref_mut()?.kind.param_mut(param)
            }
            ParamAddress::Listener(param) => self.listener.param_mut(param),
        };
        Some((param?, &mut self.retirement))
    }

    /// Rebuild pull-reachability, Tarjan SCC cycle rules, and Kahn topological schedule (`O(V + E)`).
    pub fn rebuild_schedule(&mut self) {
        graph_topology::rebuild_schedule(&mut self.nodes, &self.edges, &mut self.scratch);
        self.topology_dirty = false;
    }

    /// Render the next block into stereo output buffers (`left`, `right`); answers its frames.
    pub fn render_quantum_stereo(
        &mut self,
        out_left: &mut [f32; RENDER_QUANTUM_FRAMES],
        out_right: &mut [f32; RENDER_QUANTUM_FRAMES],
    ) -> usize {
        let mut slices = [out_left, out_right];
        self.render_quantum(&mut slices)
    }

    /// Render the next block into `out_channels` (`1..=MAX_CHANNELS`); answers its frames
    /// ([`Self::next_block_frames`]), which is the whole quantum when that is at most 128.
    pub fn render_quantum(&mut self, out_channels: &mut [&mut [f32; RENDER_QUANTUM_FRAMES]]) -> usize {
        if self.topology_dirty {
            self.rebuild_schedule();
        }
        flush_pending_events(&mut self.event_tx, &mut self.pending_events);
        let frame = self.current_frame;
        let sr = self.sample_rate;
        let quantum = self.quantum;
        let frames = self.next_block_frames();
        for node in self.nodes.iter_mut().flatten() {
            for bus in node.inputs.iter_mut().chain(node.outputs.iter_mut()) {
                bus.set_frames(frames);
            }
        }
        self.dest_mix_bus.set_frames(frames);

        // Phase 1: cycle-breaking DelayNodes pre-emit a block strictly from prior quanta.
        for &id in &self.scratch.cycle_delays {
            let idx = id as usize;
            // Gather any incoming delayTime param modulation from prior quantum outputs.
            let mut has_mod = false;
            let mut mod_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
            for edge in self.scratch.incoming.to(&self.edges, idx) {
                if !matches!(edge.target, EdgeTarget::Param { param: ParamIndex(0), .. }) {
                    continue;
                }
                if let Some(bus) = source_output(&self.nodes, edge) {
                    bus.mix_to_mono(&mut mod_buf[..frames]);
                    has_mod = true;
                }
            }
            if let Some(nd) = self.nodes[idx].as_deref_mut() {
                // A cycle delay is active while its tail from earlier input lasts.
                nd.active = nd.tail_left > 0;
                let (kind, outputs) = (&mut nd.kind, &mut nd.outputs);
                if let NodeKind::Delay(delay) = kind {
                    let mod_opt = has_mod.then(|| &mod_buf[..frames]);
                    delay.read_cycle_output(frame, sr, mod_opt, quantum, &mut outputs[0], &mut self.retirement);
                    flush_denormals(&mut outputs[0]);
                }
                if !nd.active {
                    outputs[0].silence(1);
                }
            }
        }

        // Phase 2: topological forward evaluation.
        let topo_len = self.scratch.topo_order.len();
        // The listener is evaluated once per block, after whatever feeds its params.
        let listener_at = self.scratch.listener_prefix.min(topo_len);
        for ti in 0..=topo_len {
            if ti == listener_at {
                self.evaluate_listener(frame, frames);
            }
            if ti == topo_len {
                break;
            }
            let id = self.scratch.topo_order[ti];
            let idx = id as usize;
            let is_cycle_delay = self.scratch.is_cycle_delay[idx];

            // Gather inputs and param modulation by taking the target node temporarily out of its slot
            // (zero allocation, zero borrow conflicts with upstream `self.nodes[src]`).
            let Some(mut node) = self.nodes[idx].take() else {
                continue;
            };

            // Self-edges read the outputs of the node taken out of its slot above.
            // Every other source stays in the graph, including directly linked worklets.
            let incoming = self.scratch.incoming.to(&self.edges, idx).filter_map(|edge| {
                let source = self.nodes[edge.src_node.0 as usize].as_deref();
                let outputs = if edge.src_node.0 == id { &node.outputs } else { &source?.outputs };
                let bus = outputs.get(edge.src_output as usize)?;
                Some((edge, bus, source))
            });

            // 2a. Mix incoming audio edges per input port according to W3C §1.6. An input is
            // active when an actively processing node feeds it. An inactive source feeds one
            // channel of silence. Determine the width of every input before mixing.
            let n_in = node.inputs.len();
            if n_in > 0 {
                let audio = incoming.clone().filter_map(|(edge, bus, source)| {
                    let EdgeTarget::NodeInput { input, .. } = edge.target else { return None };
                    let input = input as usize;
                    (input < n_in).then_some((input, bus, source.map_or(node.active, |src| src.active)))
                });
                let widths = &mut self.input_channel_counts[..n_in];
                widths.fill(0);
                node.input_active.fill(false);
                for (input, bus, active) in audio.clone() {
                    widths[input] = widths[input].max(bus.channels());
                    node.input_active[input] |= active;
                }
                for (input, &width) in node.inputs.iter_mut().zip(widths.iter()) {
                    input.silence(compute_channel_count(node.channel_count_mode, node.channel_count, width));
                }
                for (input, bus, _) in audio {
                    node.inputs[input].mix_from(bus, node.channel_interpretation);
                }
            }
            let any_input = node.input_active.iter().any(|&a| a);

            if let NodeKind::Worklet(w) = &mut node.kind {
                w.begin_block(frame, ti);
            }

            // 2b. Mix incoming AudioParam modulation (downmixed to mono via Speakers).
            for p in 0..node.param_mod.len() {
                node.param_has_mod[p] = false;
                node.param_mod[p].fill(0.0);
            }
            if !node.param_mod.is_empty() {
                for (edge, bus, source) in incoming {
                    let EdgeTarget::Param { param, .. } = edge.target else { continue };
                    let p = param.0 as usize;
                    let Some(modulation) = node.param_mod.get_mut(p) else { continue };
                    if let (NodeKind::Worklet(worklet), Some(src)) = (&mut node.kind, source) {
                        worklet.param_input(p, !node.param_has_mod[p], &src.kind, edge.src_output);
                    }
                    bus.mix_to_mono(&mut modulation[..frames]);
                    node.param_has_mod[p] = true;
                }
            }

            // 2c. Process node DSP. Sources and worklets say whether they were actively
            // processing; every other node follows its inputs, plus its tail.
            let tail = node.kind.tail(sr, quantum);
            if is_cycle_delay {
                if let NodeKind::Delay(n) = &mut node.kind {
                    n.write_cycle_input(&node.inputs[0]);
                }
                node.tail_left = match tail {
                    Tail::Frames(n) if any_input => n,
                    _ => node.tail_left.saturating_sub(frames as u64),
                };
                self.nodes[idx] = Some(node);
                continue;
            }
            let mut ended = false;
            let mut active = any_input;
            let interpretation = node.channel_interpretation;
            {
                let (kind, inputs, input_active, outputs, param_mod, param_has_mod) = (
                    &mut node.kind,
                    &node.inputs,
                    &node.input_active,
                    &mut node.outputs,
                    &node.param_mod,
                    &node.param_has_mod,
                );
                let m = |p: usize| pmod(p, param_has_mod, param_mod, frames);
                match kind {
                    NodeKind::Worklet(n) => {
                        active = n.process(
                            frame, sr, inputs, input_active, outputs,
                            param_has_mod, param_mod, &mut self.retirement,
                        );
                    }
                    NodeKind::Destination { .. } => {}
                    NodeKind::Gain(n) => {
                        n.process(frame, sr, &inputs[0], m(0), &mut outputs[0], &mut self.retirement);
                    }
                    NodeKind::Oscillator(n) => {
                        ended = n.process(frame, sr, m(0), m(1), &mut outputs[0], &mut self.retirement);
                        active = n.playing();
                    }
                    NodeKind::AudioBufferSource(n) => {
                        ended = n.process(frame, sr, m(0), m(1), &mut outputs[0], &mut self.retirement);
                        active = n.playing();
                    }
                    NodeKind::ConstantSource(n) => {
                        ended = n.process(frame, sr, m(0), &mut outputs[0], &mut self.retirement);
                        active = n.playing();
                    }
                    NodeKind::BiquadFilter(n) => {
                        n.process(
                            frame, sr, &inputs[0], m(0), m(1), m(2), m(3),
                            &mut outputs[0], &mut self.retirement,
                        );
                    }
                    NodeKind::IirFilter(n) => n.process(&inputs[0], &mut outputs[0]),
                    NodeKind::Delay(n) => {
                        n.process(frame, sr, &inputs[0], m(0), &mut outputs[0], &mut self.retirement);
                    }
                    NodeKind::StereoPanner(n) => {
                        n.process(frame, sr, &inputs[0], m(0), &mut outputs[0], &mut self.retirement);
                    }
                    NodeKind::Panner(n) => {
                        let mods = [m(0), m(1), m(2), m(3), m(4), m(5)];
                        n.process(
                            frame, sr, &self.listener, &inputs[0], mods,
                            &mut outputs[0], &mut self.retirement,
                        );
                    }
                    NodeKind::DynamicsCompressor(n) => {
                        let mods = [m(0), m(1), m(2), m(3), m(4)];
                        n.process(frame, sr, &inputs[0], mods, &mut outputs[0], &mut self.retirement);
                    }
                    NodeKind::WaveShaper(n) => {
                        n.process(&inputs[0], &mut outputs[0]);
                        if n.has_dc_output() {
                            active = true;
                        }
                    }
                    NodeKind::Convolver(n) => n.process(&inputs[0], interpretation, &mut outputs[0]),
                    NodeKind::ChannelSplitter(n) => n.process(&inputs[0], outputs),
                    NodeKind::ChannelMerger(n) => n.process(inputs, &mut outputs[0]),
                    NodeKind::Analyser(n) => n.process(&inputs[0], &mut outputs[0]),
                    NodeKind::MediaElementSource(n) => {
                        n.process(sr, &mut outputs[0]);
                        active = true;
                    }
                    NodeKind::MediaStreamSource(n) => active = n.process(sr, &mut outputs[0]),
                    NodeKind::MediaStreamDestination(n) => n.process(&inputs[0]),
                }
            }
            active = match tail {
                Tail::None => active,
                Tail::Frames(n) => {
                    node.tail_left = if active {
                        n
                    } else {
                        node.tail_left.saturating_sub(frames as u64)
                    };
                    active || node.tail_left > 0
                }
                Tail::Ringing => {
                    let dsp_ringing = match &node.kind {
                        NodeKind::BiquadFilter(n) => n.has_tail_state(),
                        NodeKind::IirFilter(n) => n.has_tail_state(),
                        NodeKind::DynamicsCompressor(n) => n.has_pending_tail(),
                        NodeKind::Panner(n) => n.has_pending_tail(),
                        _ => false,
                    };
                    active || dsp_ringing || node.outputs.iter().any(|o| !o.is_silent())
                }
            };
            node.active = active;
            for out in &mut node.outputs {
                if active {
                    flush_denormals(out);
                } else {
                    out.silence(1);
                }
            }
            self.nodes[idx] = Some(node);

            if ended {
                emit_graph_event(
                    &mut self.event_tx,
                    &mut self.pending_events,
                    &mut self.offline_events,
                    GraphEvent::SourceEnded { node: NodeId(id) },
                );
            }
        }
        flush_pending_events(&mut self.event_tx, &mut self.pending_events);

        // Phase 3: write Destination(0)'s mixed output into `out_channels` and advance clock.
        let target_ch = out_channels.len();
        if target_ch > 0 {
            self.dest_mix_bus.silence(target_ch);
            if let Some(dest) = self.nodes[0].as_deref() {
                self.dest_mix_bus
                    .mix_from(&dest.inputs[0], dest.channel_interpretation);
            }
            let copy_ch = target_ch.min(self.dest_mix_bus.channels());
            for (c, out_ch) in out_channels.iter_mut().take(copy_ch).enumerate() {
                out_ch[..frames].copy_from_slice(self.dest_mix_bus.channel(c));
            }
            for out_ch in out_channels.iter_mut().skip(copy_ch) {
                out_ch.fill(0.0);
            }
        }

        self.current_frame += frames as u64;
        frames
    }

    /// Gather the listener's connected params and evaluate all nine for this block.
    fn evaluate_listener(&mut self, frame: u64, frames: usize) {
        for (index, has) in self.listener.param_has_mod.iter_mut().enumerate() {
            *has = false;
            self.listener.param_mod[index].fill(0.0);
        }
        for edge in self.scratch.incoming.listener(&self.edges) {
            let EdgeTarget::Listener { param } = edge.target else { continue };
            if let Some(bus) = source_output(&self.nodes, edge) {
                let p = param.0 as usize;
                bus.mix_to_mono(&mut self.listener.param_mod[p][..frames]);
                self.listener.param_has_mod[p] = true;
            }
        }
        self.listener.evaluate_quantum(frame, self.sample_rate, frames, &mut self.retirement);
    }
}

#[inline]
fn source_output<'a>(nodes: &'a [Option<Box<GraphNode>>], edge: &GraphEdge) -> Option<&'a AudioBus> {
    nodes[edge.src_node.0 as usize].as_ref()?.outputs.get(edge.src_output as usize)
}

#[inline]
fn pmod<'a>(
    p: usize,
    has: &[bool],
    buf: &'a [[f32; RENDER_QUANTUM_FRAMES]],
    frames: usize,
) -> Option<&'a [f32]> {
    if has.get(p).copied().unwrap_or(false) {
        Some(&buf[p][..frames])
    } else {
        None
    }
}

#[inline]
fn flush_pending_events(
    event_tx: &mut Option<SpscProducer<GraphEvent>>,
    pending_events: &mut VecDeque<GraphEvent>,
) {
    let Some(tx) = event_tx else { return };
    while let Some(ev) = pending_events.pop_front() {
        if let Err(ev) = tx.push(ev) {
            pending_events.push_front(ev);
            break;
        }
    }
}

#[inline]
fn emit_graph_event(
    event_tx: &mut Option<SpscProducer<GraphEvent>>,
    pending_events: &mut VecDeque<GraphEvent>,
    offline_events: &mut Vec<GraphEvent>,
    ev: GraphEvent,
) {
    flush_pending_events(event_tx, pending_events);
    if let Some(tx) = event_tx {
        if let Err(ev) = tx.push(ev) {
            if pending_events.len() < pending_events.capacity() {
                pending_events.push_back(ev);
            }
        }
    } else {
        offline_events.push(ev);
    }
}
