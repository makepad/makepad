//! 128-sample render-quantum `AudioGraph` with iterative Tarjan SCC cycle detection,
//! zero-delay feedback muting, cycle-breaking `DelayNode` scheduling, and Kahn topological eval.

use crate::buffer::{compute_channel_count, sanitize_quantum, sanitize_sample, AudioBus};
use crate::engine::{GraphEvent, RetiredResource};
use crate::nodes_spatial::AudioListenerState;
use crate::spsc::SpscProducer;
use crate::{AudioError, AudioLimits, MAX_CHANNELS, RENDER_QUANTUM_FRAMES};
use std::sync::Arc;

pub use crate::graph_node::{
    EdgeTarget, GraphEdge, GraphNode, NodeId, NodeKind, NodeSpec, ParamIndex,
};

/// Pre-allocated scratch buffers for zero-allocation schedule rebuilds.
struct TopologyScratch {
    reachable: Vec<bool>,
    muted_by_cycle: Vec<bool>,
    is_cycle_delay: Vec<bool>,
    cycle_delays: Vec<u32>,
    topo_order: Vec<u32>,
    // CSR forward & reverse adjacency:
    adj_head: Vec<usize>,
    adj_to: Vec<u32>,
    adj_is_audio: Vec<bool>,
    rev_head: Vec<usize>,
    rev_from: Vec<u32>,
    // Iterative Tarjan SCC state:
    index: Vec<u32>,
    lowlink: Vec<u32>,
    on_stack: Vec<bool>,
    scc_id: Vec<u32>,
    tarjan_stack: Vec<u32>,
    dfs_stack: Vec<(u32, usize)>,
    scc_members: Vec<u32>,
    // Reverse BFS & Kahn queue:
    queue: Vec<u32>,
    in_degree: Vec<u32>,
}

impl TopologyScratch {
    fn new(max_nodes: usize, max_edges: usize) -> Self {
        Self {
            reachable: vec![false; max_nodes],
            muted_by_cycle: vec![false; max_nodes],
            is_cycle_delay: vec![false; max_nodes],
            cycle_delays: Vec::with_capacity(max_nodes),
            topo_order: Vec::with_capacity(max_nodes),
            adj_head: vec![0; max_nodes + 1],
            adj_to: Vec::with_capacity(max_edges),
            adj_is_audio: Vec::with_capacity(max_edges),
            rev_head: vec![0; max_nodes + 1],
            rev_from: Vec::with_capacity(max_edges),
            index: vec![u32::MAX; max_nodes],
            lowlink: vec![0; max_nodes],
            on_stack: vec![false; max_nodes],
            scc_id: vec![u32::MAX; max_nodes],
            tarjan_stack: Vec::with_capacity(max_nodes),
            dfs_stack: Vec::with_capacity(max_nodes),
            scc_members: Vec::with_capacity(max_nodes),
            queue: Vec::with_capacity(max_nodes),
            in_degree: vec![0; max_nodes],
        }
    }
}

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
        let n = self.nodes.len();
        let sc = &mut self.scratch;

        sc.reachable.fill(false);
        sc.muted_by_cycle.fill(false);
        sc.is_cycle_delay.fill(false);
        sc.cycle_delays.clear();
        sc.topo_order.clear();

        // 1. Build forward & reverse CSR adjacency arrays without allocating.
        sc.adj_head.fill(0);
        sc.rev_head.fill(0);
        for e in &self.edges {
            let u = e.src_node.0 as usize;
            let v = edge_dst_node(e.target).0 as usize;
            if u < n && v < n && self.nodes[u].is_some() && self.nodes[v].is_some() {
                sc.adj_head[u + 1] += 1;
                sc.rev_head[v + 1] += 1;
            }
        }
        for i in 0..n {
            sc.adj_head[i + 1] += sc.adj_head[i];
            sc.rev_head[i + 1] += sc.rev_head[i];
        }
        let total_e = sc.adj_head[n];
        sc.adj_to.resize(total_e, 0);
        sc.adj_is_audio.resize(total_e, false);
        sc.rev_from.resize(total_e, 0);

        // Reuse `in_degree` temporarily as per-node write cursor.
        sc.in_degree.fill(0);
        for e in &self.edges {
            let u = e.src_node.0 as usize;
            let v = edge_dst_node(e.target).0 as usize;
            if u < n && v < n && self.nodes[u].is_some() && self.nodes[v].is_some() {
                let pos = sc.adj_head[u] + sc.in_degree[u] as usize;
                sc.adj_to[pos] = v as u32;
                sc.adj_is_audio[pos] = matches!(e.target, EdgeTarget::NodeInput { .. });
                sc.in_degree[u] += 1;
            }
        }
        sc.in_degree.fill(0);
        for e in &self.edges {
            let u = e.src_node.0 as usize;
            let v = edge_dst_node(e.target).0 as usize;
            if u < n && v < n && self.nodes[u].is_some() && self.nodes[v].is_some() {
                let pos = sc.rev_head[v] + sc.in_degree[v] as usize;
                sc.rev_from[pos] = u as u32;
                sc.in_degree[v] += 1;
            }
        }

        // 2. Pull-reachability: reverse BFS from Destination(0), Analyser, MediaStreamDest,
        // and any active scheduled sources (so onended always fires accurately).
        sc.queue.clear();
        for (i, slot) in self.nodes.iter().enumerate() {
            if let Some(node) = slot {
                if node.kind.is_sink() || node.kind.is_active_scheduled_source() {
                    sc.reachable[i] = true;
                    sc.queue.push(i as u32);
                }
            }
        }
        let mut q_head = 0usize;
        while q_head < sc.queue.len() {
            let v = sc.queue[q_head] as usize;
            q_head += 1;
            for ei in sc.rev_head[v]..sc.rev_head[v + 1] {
                let u = sc.rev_from[ei] as usize;
                if !sc.reachable[u] {
                    sc.reachable[u] = true;
                    sc.queue.push(u as u32);
                }
            }
        }

        // 3. Iterative Tarjan SCC on full directed graph (audio + param edges).
        const UNVISITED: u32 = u32::MAX;
        sc.index.fill(UNVISITED);
        sc.lowlink.fill(0);
        sc.on_stack.fill(false);
        sc.scc_id.fill(UNVISITED);
        sc.tarjan_stack.clear();
        sc.dfs_stack.clear();
        let mut next_idx = 0u32;
        let mut cur_scc = 0u32;

        for start in 0..n {
            if self.nodes[start].is_none() || !sc.reachable[start] || sc.index[start] != UNVISITED {
                continue;
            }
            sc.index[start] = next_idx;
            sc.lowlink[start] = next_idx;
            next_idx += 1;
            sc.on_stack[start] = true;
            sc.tarjan_stack.push(start as u32);
            sc.dfs_stack.push((start as u32, sc.adj_head[start]));

            while let Some(&mut (u, ref mut ei)) = sc.dfs_stack.last_mut() {
                let uu = u as usize;
                if *ei < sc.adj_head[uu + 1] {
                    let e_pos = *ei;
                    *ei += 1;
                    let v = sc.adj_to[e_pos] as usize;
                    if !sc.reachable[v] {
                        continue;
                    }
                    if sc.index[v] == UNVISITED {
                        sc.index[v] = next_idx;
                        sc.lowlink[v] = next_idx;
                        next_idx += 1;
                        sc.on_stack[v] = true;
                        sc.tarjan_stack.push(v as u32);
                        sc.dfs_stack.push((v as u32, sc.adj_head[v]));
                    } else if sc.on_stack[v] {
                        sc.lowlink[uu] = sc.lowlink[uu].min(sc.index[v]);
                    }
                } else {
                    sc.dfs_stack.pop();
                    if let Some(&(parent, _)) = sc.dfs_stack.last() {
                        sc.lowlink[parent as usize] =
                            sc.lowlink[parent as usize].min(sc.lowlink[uu]);
                    }
                    if sc.lowlink[uu] == sc.index[uu] {
                        sc.scc_members.clear();
                        while let Some(w) = sc.tarjan_stack.pop() {
                            sc.on_stack[w as usize] = false;
                            sc.scc_id[w as usize] = cur_scc;
                            sc.scc_members.push(w);
                            if w == u {
                                break;
                            }
                        }
                        let is_cyclic = if sc.scc_members.len() > 1 {
                            true
                        } else {
                            let w = sc.scc_members[0] as usize;
                            (sc.adj_head[w]..sc.adj_head[w + 1]).any(|k| sc.adj_to[k] as usize == w)
                        };
                        if is_cyclic {
                            let mut found_delay = false;
                            // A DelayNode breaks a cycle only when the cycle enters via its
                            // audio input (not purely via delayTime param) and leaves to the SCC.
                            for &m in &sc.scc_members {
                                let mi = m as usize;
                                let is_d = self.nodes[mi]
                                    .as_ref()
                                    .is_some_and(|nd| nd.kind.is_delay());
                                if !is_d {
                                    continue;
                                }
                                let has_out_in_scc = (sc.adj_head[mi]..sc.adj_head[mi + 1])
                                    .any(|k| sc.scc_id[sc.adj_to[k] as usize] == cur_scc);
                                if !has_out_in_scc {
                                    continue;
                                }
                                let has_audio_in_from_scc = sc.scc_members.iter().any(|&src_m| {
                                    let si = src_m as usize;
                                    (sc.adj_head[si]..sc.adj_head[si + 1])
                                        .any(|k| sc.adj_to[k] == m && sc.adj_is_audio[k])
                                });
                                if has_audio_in_from_scc {
                                    found_delay = true;
                                    sc.is_cycle_delay[mi] = true;
                                    sc.cycle_delays.push(m);
                                }
                            }
                            if !found_delay {
                                for &m in &sc.scc_members {
                                    sc.muted_by_cycle[m as usize] = true;
                                }
                            }
                        }
                        cur_scc += 1;
                    }
                }
            }
        }

        // 4. Kahn topological sort over reachable non-muted nodes (cutting outgoing edges from cycle delays).
        for _pass in 0..2 {
            sc.topo_order.clear();
            sc.in_degree.fill(0);
            for u in 0..n {
                if !sc.reachable[u] || sc.muted_by_cycle[u] || sc.is_cycle_delay[u] {
                    continue;
                }
                for ei in sc.adj_head[u]..sc.adj_head[u + 1] {
                    let v = sc.adj_to[ei] as usize;
                    if sc.reachable[v] && !sc.muted_by_cycle[v] {
                        sc.in_degree[v] += 1;
                    }
                }
            }
            sc.queue.clear();
            for v in 0..n {
                if self.nodes[v].is_some()
                    && sc.reachable[v]
                    && !sc.muted_by_cycle[v]
                    && sc.in_degree[v] == 0
                {
                    sc.queue.push(v as u32);
                }
            }
            let mut kh = 0usize;
            while kh < sc.queue.len() {
                let u = sc.queue[kh];
                kh += 1;
                sc.topo_order.push(u);
                let uu = u as usize;
                if sc.is_cycle_delay[uu] {
                    continue;
                }
                for ei in sc.adj_head[uu]..sc.adj_head[uu + 1] {
                    let v = sc.adj_to[ei] as usize;
                    if sc.reachable[v] && !sc.muted_by_cycle[v] && sc.in_degree[v] > 0 {
                        sc.in_degree[v] -= 1;
                        if sc.in_degree[v] == 0 {
                            sc.queue.push(v as u32);
                        }
                    }
                }
            }
            // If a zero-delay sub-cycle remained inside a mixed SCC, mute those remaining nodes and re-sort.
            let mut found_residual_cycle = false;
            for v in 0..n {
                if self.nodes[v].is_some()
                    && sc.reachable[v]
                    && !sc.muted_by_cycle[v]
                    && sc.in_degree[v] > 0
                {
                    sc.muted_by_cycle[v] = true;
                    found_residual_cycle = true;
                }
            }
            if !found_residual_cycle {
                break;
            }
        }

        // Zero outputs of any muted-by-cycle nodes right away.
        for (i, slot) in self.nodes.iter_mut().enumerate() {
            if sc.muted_by_cycle[i] {
                if let Some(nd) = slot {
                    for out in &mut nd.outputs {
                        out.silence(1);
                    }
                }
            }
        }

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
                let ch_hint = nd.channel_count;
                let (kind, outputs) = (&mut nd.kind, &mut nd.outputs);
                if let NodeKind::Delay(delay) = kind {
                    let mod_opt = if has_mod { Some(&mod_buf) } else { None };
                    delay.read_cycle_output(frame, sr, mod_opt, ch_hint, &mut outputs[0], &mut retire_curve);
                    sanitize_quantum(&mut outputs[0]);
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

            // 2a. Mix incoming audio edges per input port according to W3C §1.6.
            let n_in = node.inputs.len();
            let max_ch_per_in = &mut self.input_channel_counts[..n_in];
            if n_in > 0 {
                max_ch_per_in.fill(0);
                for e in &self.edges {
                    if let EdgeTarget::NodeInput { node: dst_id, input } = e.target {
                        if dst_id.0 == id {
                            let inp = input as usize;
                            if inp < n_in {
                                if let Some(src) = self.nodes[e.src_node.0 as usize].as_deref() {
                                    if let Some(bus) = src.outputs.get(e.src_output as usize) {
                                        max_ch_per_in[inp] = max_ch_per_in[inp].max(bus.channels());
                                    }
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
                        if dst_id.0 == id {
                            let inp = input as usize;
                            if inp < n_in {
                                if let Some(src) = self.nodes[e.src_node.0 as usize].as_deref() {
                                    if let Some(bus) = src.outputs.get(e.src_output as usize) {
                                        node.inputs[inp]
                                            .mix_from(bus, node.channel_interpretation);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // 2b. Mix incoming AudioParam modulation (downmixed to mono via Speakers).
            for p in 0..node.param_mod.len() {
                node.param_has_mod[p] = false;
                node.param_mod[p].fill(0.0);
            }
            if !node.param_mod.is_empty() {
                for e in &self.edges {
                    if let EdgeTarget::Param { node: dst_id, param } = e.target {
                        if dst_id.0 == id {
                            let p = param.0 as usize;
                            if p < node.param_mod.len() {
                                if let Some(src) = self.nodes[e.src_node.0 as usize].as_deref() {
                                    if let Some(bus) = src.outputs.get(e.src_output as usize) {
                                        bus.mix_to_mono(&mut node.param_mod[p]);
                                        node.param_has_mod[p] = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // 2c. Process node DSP.
            let mut ended = false;
            {
                let (kind, inputs, outputs, param_mod, param_has_mod) = (
                    &mut node.kind,
                    &node.inputs,
                    &mut node.outputs,
                    &node.param_mod,
                    &node.param_has_mod,
                );
                match kind {
                    NodeKind::Worklet(n) => {
                        let was_active = n.active;
                        n.process(
                            frame, sr, inputs, max_ch_per_in, outputs,
                            param_has_mod, param_mod, &mut retire_curve,
                        );
                        self.topology_dirty |= was_active && !n.active;
                    }
                    NodeKind::Destination { .. } => {}
                    NodeKind::Gain(n) => {
                        n.process(
                            frame,
                            sr,
                            &inputs[0],
                            pmod(0, param_has_mod, param_mod),
                            &mut outputs[0],
                            &mut retire_curve,
                        );
                    }
                    NodeKind::Oscillator(n) => {
                        ended = n.process(
                            frame,
                            sr,
                            pmod(0, param_has_mod, param_mod),
                            pmod(1, param_has_mod, param_mod),
                            &mut outputs[0],
                            &mut retire_curve,
                        );
                    }
                    NodeKind::AudioBufferSource(n) => {
                        ended = n.process(
                            frame,
                            sr,
                            pmod(0, param_has_mod, param_mod),
                            pmod(1, param_has_mod, param_mod),
                            &mut outputs[0],
                            &mut retire_curve,
                        );
                    }
                    NodeKind::ConstantSource(n) => {
                        ended = n.process(
                            frame,
                            sr,
                            pmod(0, param_has_mod, param_mod),
                            &mut outputs[0],
                            &mut retire_curve,
                        );
                    }
                    NodeKind::BiquadFilter(n) => {
                        n.process(
                            frame,
                            sr,
                            &inputs[0],
                            pmod(0, param_has_mod, param_mod),
                            pmod(1, param_has_mod, param_mod),
                            pmod(2, param_has_mod, param_mod),
                            pmod(3, param_has_mod, param_mod),
                            &mut outputs[0],
                            &mut retire_curve,
                        );
                    }
                    NodeKind::IirFilter(n) => n.process(&inputs[0], &mut outputs[0]),
                    NodeKind::Delay(n) => {
                        if is_cycle_delay {
                            n.write_cycle_input(&inputs[0]);
                        } else {
                            n.process(
                                frame,
                                sr,
                                &inputs[0],
                                pmod(0, param_has_mod, param_mod),
                                &mut outputs[0],
                                &mut retire_curve,
                            );
                        }
                    }
                    NodeKind::StereoPanner(n) => {
                        n.process(
                            frame,
                            sr,
                            &inputs[0],
                            pmod(0, param_has_mod, param_mod),
                            &mut outputs[0],
                            &mut retire_curve,
                        );
                    }
                    NodeKind::Panner(n) => {
                        let mods = [
                            pmod(0, param_has_mod, param_mod),
                            pmod(1, param_has_mod, param_mod),
                            pmod(2, param_has_mod, param_mod),
                            pmod(3, param_has_mod, param_mod),
                            pmod(4, param_has_mod, param_mod),
                            pmod(5, param_has_mod, param_mod),
                        ];
                        n.process(
                            frame,
                            sr,
                            &self.listener,
                            &inputs[0],
                            mods,
                            &mut outputs[0],
                            &mut retire_curve,
                        );
                    }
                    NodeKind::DynamicsCompressor(n) => {
                        let mods = [
                            pmod(0, param_has_mod, param_mod),
                            pmod(1, param_has_mod, param_mod),
                            pmod(2, param_has_mod, param_mod),
                            pmod(3, param_has_mod, param_mod),
                            pmod(4, param_has_mod, param_mod),
                        ];
                        n.process(frame, sr, &inputs[0], mods, &mut outputs[0], &mut retire_curve);
                    }
                    NodeKind::WaveShaper(n) => n.process(&inputs[0], &mut outputs[0]),
                    NodeKind::Convolver(n) => n.process(&inputs[0], &mut outputs[0]),
                    NodeKind::ChannelSplitter(n) => n.process(&inputs[0], outputs),
                    NodeKind::ChannelMerger(n) => n.process(inputs, &mut outputs[0]),
                    NodeKind::Analyser(n) => n.process(&inputs[0], &mut outputs[0]),
                    NodeKind::MediaElementSource(n) => n.process(sr, &mut outputs[0]),
                    NodeKind::MediaStreamSource(n) => n.process(&mut outputs[0]),
                    NodeKind::MediaStreamDestination(n) => n.process(&inputs[0]),
                }
            }

            for out in &mut node.outputs {
                sanitize_quantum(out);
            }
            self.nodes[idx] = Some(node);

            if ended {
                emit_graph_event(
                    &self.event_tx,
                    &mut self.offline_events,
                    GraphEvent::SourceEnded { node: NodeId(id) },
                );
            }
        }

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
                let src = self.dest_mix_bus.channel(c);
                for i in 0..RENDER_QUANTUM_FRAMES {
                    out_ch[i] = sanitize_sample(src[i]);
                }
            }
            for out_ch in out_channels.iter_mut().skip(copy_ch) {
                out_ch.fill(0.0);
            }
        }

        self.current_frame += RENDER_QUANTUM_FRAMES as u64;
    }
}

#[inline]
fn edge_dst_node(target: EdgeTarget) -> NodeId {
    match target {
        EdgeTarget::NodeInput { node, .. } | EdgeTarget::Param { node, .. } => node,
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
fn emit_graph_event(
    event_tx: &Option<SpscProducer<GraphEvent>>,
    offline_events: &mut Vec<GraphEvent>,
    ev: GraphEvent,
) {
    if let Some(ref tx) = event_tx {
        let _ = tx.push(ev);
    } else {
        offline_events.push(ev);
    }
}
