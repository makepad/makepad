//! 128-sample render-quantum `AudioGraph` with iterative Tarjan SCC cycle detection,
//! zero-delay feedback muting, cycle-breaking `DelayNode` scheduling, and Kahn topological eval.

use crate::buffer::{compute_channel_count, flush_denormals, AudioBus};
use crate::engine::{GraphEvent, RetiredResource};
use crate::nodes_spatial::AudioListenerState;
use crate::graph_topology::{self, TopologyScratch};
use crate::spsc::SpscProducer;
use crate::{AudioError, AudioLimits, MAX_CHANNELS, RENDER_QUANTUM_FRAMES};
use std::collections::VecDeque;
use std::sync::Arc;

pub use crate::graph_node::{
    EdgeTarget, GraphEdge, GraphNode, NodeId, NodeKind, NodeSpec, ParamIndex, Tail,
};


/// Complete 128-sample pull-evaluated W3C audio graph.
pub struct AudioGraph {
    sample_rate: f32,
    limits: AudioLimits,
    current_frame: u64,
    nodes: Vec<Option<Box<GraphNode>>>,
    live_node_count: usize,
    edges: Vec<GraphEdge>,
    pub listener: AudioListenerState,
    topology_dirty: bool,
    scratch: TopologyScratch,
    event_tx: Option<SpscProducer<GraphEvent>>,
    retired_tx: Option<SpscProducer<RetiredResource>>,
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
            nodes,
            live_node_count: 1,
            edges: Vec::with_capacity(max_edges),
            listener,
            topology_dirty: true,
            scratch: TopologyScratch::new(cap, max_edges),
            event_tx,
            retired_tx,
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
        let node = Box::new(GraphNode::from_spec(id, spec, self.sample_rate, &self.limits)?);
        self.insert_preallocated_node(id, node)?;
        Ok(id)
    }

    /// Insert a pre-allocated node at `id` without allocating on the audio thread.
    pub fn insert_preallocated_node(
        &mut self,
        id: NodeId,
        node: Box<GraphNode>,
    ) -> Result<(), AudioError> {
        let idx = id.0 as usize;
        if idx == 0 || idx >= self.nodes.len() {
            self.retire(RetiredResource::Node(node));
            return Err(AudioError::QuotaExceeded("node id out of bounds".into()));
        }
        if let Some(old) = self.nodes[idx].replace(node) {
            self.retire(RetiredResource::Node(old));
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
            self.edges.retain(|e| {
                e.src_node != id
                    && match e.target {
                        EdgeTarget::NodeInput { node, .. } | EdgeTarget::Param { node, .. } => {
                            node != id
                        }
                    }
            });
            self.retire(RetiredResource::Node(old));
            self.topology_dirty = true;
        }
    }

    /// Connect `(src_node, src_output)` to an input port or `AudioParam`. Duplicate edges are no-ops.
    pub fn connect(&mut self, edge: GraphEdge) -> Result<(), AudioError> {
        let src = self
            .node(edge.src_node)
            .ok_or_else(|| AudioError::InvalidAccess("source node does not exist".into()))?;
        if (edge.src_output as usize) >= src.kind.num_outputs() {
            return Err(AudioError::IndexSize(format!(
                "output index {} out of range",
                edge.src_output
            )));
        }
        match edge.target {
            EdgeTarget::NodeInput { node, input } => {
                let dst = self
                    .node(node)
                    .ok_or_else(|| AudioError::InvalidAccess("destination node missing".into()))?;
                if (input as usize) >= dst.kind.num_inputs() {
                    return Err(AudioError::IndexSize(format!(
                        "input index {input} out of range"
                    )));
                }
            }
            EdgeTarget::Param { node, param } => {
                let dst = self
                    .node(node)
                    .ok_or_else(|| AudioError::InvalidAccess("destination node missing".into()))?;
                if (param.0 as usize) >= dst.kind.num_params() {
                    return Err(AudioError::IndexSize(format!(
                        "param index {} out of range",
                        param.0
                    )));
                }
            }
        }
        if self.edges.contains(&edge) {
            return Ok(());
        }
        if self.edges.len() >= self.limits.max_connections_per_context {
            return Err(AudioError::QuotaExceeded(format!(
                "max connections per context ({}) exceeded",
                self.limits.max_connections_per_context
            )));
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

    #[inline]
    pub fn retire(&self, res: RetiredResource) {
        if let Some(ref tx) = self.retired_tx {
            let _ = tx.push(res);
        }
    }

    /// Rebuild pull-reachability, Tarjan SCC cycle rules, and Kahn topological schedule (`O(V + E)`).
    pub fn rebuild_schedule(&mut self) {
        graph_topology::rebuild_schedule(&mut self.nodes, &self.edges, &mut self.scratch);
        self.topology_dirty = false;
    }

    /// Render one 128-sample quantum into stereo output buffers (`left`, `right`).
    pub fn render_quantum_stereo(
        &mut self,
        out_left: &mut [f32; RENDER_QUANTUM_FRAMES],
        out_right: &mut [f32; RENDER_QUANTUM_FRAMES],
    ) {
        let mut slices = [out_left, out_right];
        self.render_quantum(&mut slices);
    }

    /// Render one 128-sample quantum into `out_channels` (`1..=MAX_CHANNELS`).
    pub fn render_quantum(&mut self, out_channels: &mut [&mut [f32; RENDER_QUANTUM_FRAMES]]) {
        if self.topology_dirty {
            self.rebuild_schedule();
        }
        flush_pending_events(&self.event_tx, &mut self.pending_events);
        let frame = self.current_frame;
        let sr = self.sample_rate;
        let retired_tx = &self.retired_tx;
        let mut retire_curve = |curve: Arc<[f32]>| {
            if let Some(ref tx) = retired_tx {
                let _ = tx.push(RetiredResource::Curve(curve));
            }
        };

        // Pre-pass: evaluate AudioListener parameters once per quantum.
        self.listener.evaluate_quantum(frame, sr, &mut retire_curve);

        // Phase 1: cycle-breaking DelayNodes pre-emit 128 samples strictly from prior quanta.
        let num_cycle_delays = self.scratch.cycle_delays.len();
        for ci in 0..num_cycle_delays {
            let id = self.scratch.cycle_delays[ci];
            let idx = id as usize;
            // Gather any incoming delayTime param modulation from prior quantum outputs.
            let mut has_mod = false;
            let mut mod_buf = [0.0f32; RENDER_QUANTUM_FRAMES];
            for e in &self.edges {
                if let EdgeTarget::Param { node, param } = e.target {
                    if node.0 == id && param.0 == 0 {
                        if let Some(src) = self.nodes[e.src_node.0 as usize].as_deref() {
                            if let Some(bus) = src.outputs.get(e.src_output as usize) {
                                bus.mix_to_mono(&mut mod_buf);
                                has_mod = true;
                            }
                        }
                    }
                }
            }
            if let Some(nd) = self.nodes[idx].as_deref_mut() {
                // A cycle delay is active while its tail from earlier input lasts.
                nd.active = nd.tail_left > 0;
                let (kind, outputs) = (&mut nd.kind, &mut nd.outputs);
                if let NodeKind::Delay(delay) = kind {
                    let mod_opt = if has_mod { Some(&mod_buf) } else { None };
                    delay.read_cycle_output(frame, sr, mod_opt, &mut outputs[0], &mut retire_curve);
                    flush_denormals(&mut outputs[0]);
                }
                if !nd.active {
                    outputs[0].silence(1);
                }
            }
        }

        // Phase 2: topological forward evaluation.
        let topo_len = self.scratch.topo_order.len();
        for ti in 0..topo_len {
            let id = self.scratch.topo_order[ti];
            let idx = id as usize;
            if self.scratch.muted_by_cycle[idx] {
                if let Some(nd) = self.nodes[idx].as_deref_mut() {
                    nd.active = false;
                    for inp in &mut nd.inputs {
                        inp.silence(1);
                    }
                    for out in &mut nd.outputs {
                        out.silence(1);
                    }
                }
                continue;
            }
            let is_cycle_delay = self.scratch.is_cycle_delay[idx];

            // Gather inputs and param modulation by taking the target node temporarily out of its slot
            // (zero allocation, zero borrow conflicts with upstream `self.nodes[src]`).
            let Some(mut node) = self.nodes[idx].take() else {
                continue;
            };

            // 2a. Mix incoming audio edges per input port according to W3C §1.6. An input is
            // active when an actively processing node feeds it; an inactive node feeds one
            // channel of silence. Self-edges (e.g. a cycle-breaking DelayNode connected to itself)
            // read from `node.outputs` directly while `node` is taken out of `self.nodes`.
            let n_in = node.inputs.len();
            let max_ch_per_in = &mut self.input_channel_counts[..n_in];
            if n_in > 0 {
                max_ch_per_in.fill(0);
                node.input_active.fill(false);
                for e in &self.edges {
                    if let EdgeTarget::NodeInput { node: dst_id, input } = e.target {
                        let inp = input as usize;
                        if dst_id.0 == id && inp < n_in {
                            let src_ref = if e.src_node.0 == id {
                                Some(&node)
                            } else {
                                self.nodes[e.src_node.0 as usize].as_ref()
                            };
                            if let Some(src) = src_ref {
                                if let Some(bus) = src.outputs.get(e.src_output as usize) {
                                    max_ch_per_in[inp] = max_ch_per_in[inp].max(bus.channels());
                                    node.input_active[inp] |= src.active;
                                }
                            }
                        }
                    }
                }
                for inp in 0..n_in {
                    let computed = compute_channel_count(
                        node.channel_count_mode,
                        node.channel_count,
                        max_ch_per_in[inp],
                    );
                    node.inputs[inp].silence(computed);
                }
                for e in &self.edges {
                    if let EdgeTarget::NodeInput { node: dst_id, input } = e.target {
                        let inp = input as usize;
                        if dst_id.0 == id && inp < n_in {
                            if e.src_node.0 == id {
                                let (inputs, outputs) = (&mut node.inputs, &node.outputs);
                                if let Some(bus) = outputs.get(e.src_output as usize) {
                                    inputs[inp].mix_from(bus, node.channel_interpretation);
                                }
                            } else if let Some(src) = self.nodes[e.src_node.0 as usize].as_deref() {
                                if let Some(bus) = src.outputs.get(e.src_output as usize) {
                                    node.inputs[inp].mix_from(bus, node.channel_interpretation);
                                }
                            }
                        }
                    }
                }
            }
            let any_input = node.input_active.iter().any(|&a| a);

            // 2b. Mix incoming AudioParam modulation (downmixed to mono via Speakers).
            for p in 0..node.param_mod.len() {
                node.param_has_mod[p] = false;
                node.param_mod[p].fill(0.0);
            }
            if !node.param_mod.is_empty() {
                for e in &self.edges {
                    if let EdgeTarget::Param { node: dst_id, param } = e.target {
                        let p = param.0 as usize;
                        if dst_id.0 == id && p < node.param_mod.len() {
                            if e.src_node.0 == id {
                                let (param_mod, param_has_mod, outputs) = (
                                    &mut node.param_mod,
                                    &mut node.param_has_mod,
                                    &node.outputs,
                                );
                                if let Some(bus) = outputs.get(e.src_output as usize) {
                                    bus.mix_to_mono(&mut param_mod[p]);
                                    param_has_mod[p] = true;
                                }
                            } else if let Some(src) = self.nodes[e.src_node.0 as usize].as_deref() {
                                if let Some(bus) = src.outputs.get(e.src_output as usize) {
                                    bus.mix_to_mono(&mut node.param_mod[p]);
                                    node.param_has_mod[p] = true;
                                }
                            }
                        }
                    }
                }
            }

            // 2c. Process node DSP. Sources and worklets say whether they were actively
            // processing; every other node follows its inputs, plus its tail.
            let tail = node.kind.tail(sr);
            if is_cycle_delay {
                if let NodeKind::Delay(n) = &mut node.kind {
                    n.write_cycle_input(&node.inputs[0]);
                }
                node.tail_left = match tail {
                    Tail::Frames(n) if any_input => n,
                    _ => node.tail_left.saturating_sub(RENDER_QUANTUM_FRAMES as u64),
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
                let m = |p: usize| pmod(p, param_has_mod, param_mod);
                match kind {
                    NodeKind::Worklet(n) => {
                        active = n.process(
                            frame, sr, inputs, input_active, outputs,
                            param_has_mod, param_mod, &mut retire_curve,
                        );
                    }
                    NodeKind::Destination { .. } => {}
                    NodeKind::Gain(n) => {
                        n.process(frame, sr, &inputs[0], m(0), &mut outputs[0], &mut retire_curve);
                    }
                    NodeKind::Oscillator(n) => {
                        ended = n.process(frame, sr, m(0), m(1), &mut outputs[0], &mut retire_curve);
                        active = n.playing();
                    }
                    NodeKind::AudioBufferSource(n) => {
                        ended = n.process(frame, sr, m(0), m(1), &mut outputs[0], &mut retire_curve);
                        active = n.playing();
                    }
                    NodeKind::ConstantSource(n) => {
                        ended = n.process(frame, sr, m(0), &mut outputs[0], &mut retire_curve);
                        active = n.playing();
                    }
                    NodeKind::BiquadFilter(n) => {
                        n.process(
                            frame, sr, &inputs[0], m(0), m(1), m(2), m(3),
                            &mut outputs[0], &mut retire_curve,
                        );
                    }
                    NodeKind::IirFilter(n) => n.process(&inputs[0], &mut outputs[0]),
                    NodeKind::Delay(n) => {
                        n.process(frame, sr, &inputs[0], m(0), &mut outputs[0], &mut retire_curve);
                    }
                    NodeKind::StereoPanner(n) => {
                        n.process(frame, sr, &inputs[0], m(0), &mut outputs[0], &mut retire_curve);
                    }
                    NodeKind::Panner(n) => {
                        let mods = [m(0), m(1), m(2), m(3), m(4), m(5)];
                        n.process(
                            frame, sr, &self.listener, &inputs[0], mods,
                            &mut outputs[0], &mut retire_curve,
                        );
                    }
                    NodeKind::DynamicsCompressor(n) => {
                        let mods = [m(0), m(1), m(2), m(3), m(4)];
                        n.process(frame, sr, &inputs[0], mods, &mut outputs[0], &mut retire_curve);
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
                    NodeKind::MediaStreamSource(n) => {
                        n.process(&mut outputs[0]);
                        active = true;
                    }
                    NodeKind::MediaStreamDestination(n) => n.process(&inputs[0]),
                }
            }
            active = match tail {
                Tail::None => active,
                Tail::Frames(n) => {
                    node.tail_left = if active {
                        n
                    } else {
                        node.tail_left.saturating_sub(RENDER_QUANTUM_FRAMES as u64)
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
                    &self.event_tx,
                    &mut self.pending_events,
                    &mut self.offline_events,
                    GraphEvent::SourceEnded { node: NodeId(id) },
                );
            }
        }
        flush_pending_events(&self.event_tx, &mut self.pending_events);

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
                out_ch[..RENDER_QUANTUM_FRAMES].copy_from_slice(&self.dest_mix_bus.channel(c)[..RENDER_QUANTUM_FRAMES]);
            }
            for out_ch in out_channels.iter_mut().skip(copy_ch) {
                out_ch.fill(0.0);
            }
        }

        self.current_frame += RENDER_QUANTUM_FRAMES as u64;
    }
}

#[inline]
fn pmod<'a>(
    p: usize,
    has: &[bool],
    buf: &'a [[f32; RENDER_QUANTUM_FRAMES]],
) -> Option<&'a [f32; RENDER_QUANTUM_FRAMES]> {
    if has.get(p).copied().unwrap_or(false) {
        Some(&buf[p])
    } else {
        None
    }
}

#[inline]
fn flush_pending_events(
    event_tx: &Option<SpscProducer<GraphEvent>>,
    pending_events: &mut VecDeque<GraphEvent>,
) {
    let Some(ref tx) = event_tx else { return };
    while let Some(ev) = pending_events.pop_front() {
        if let Err(ev) = tx.push(ev) {
            pending_events.push_front(ev);
            break;
        }
    }
}

#[inline]
fn emit_graph_event(
    event_tx: &Option<SpscProducer<GraphEvent>>,
    pending_events: &mut VecDeque<GraphEvent>,
    offline_events: &mut Vec<GraphEvent>,
    ev: GraphEvent,
) {
    if let Some(ref tx) = event_tx {
        flush_pending_events(event_tx, pending_events);
        if let Err(ev) = tx.push(ev) {
            if pending_events.len() < pending_events.capacity() {
                pending_events.push_back(ev);
            }
        }
    } else {
        offline_events.push(ev);
    }
}
