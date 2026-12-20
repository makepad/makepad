//! Pull-reachability, iterative Tarjan SCC cycle rules and the Kahn topological schedule of an
//! [`crate::graph::AudioGraph`], rebuilt into preallocated scratch when its topology changes.

use crate::graph_node::{EdgeTarget, GraphEdge, GraphNode, NodeId};

/// Connection indices grouped by destination, with a final row for the listener.
/// Every edit to the connection list invalidates the schedule. Keep insertion order
/// within each row for both floating-point accumulation and worklet fan-in.
pub(crate) struct Incoming {
    head: Vec<usize>,
    indices: Vec<usize>,
}

impl Incoming {
    pub(crate) fn to<'a>(
        &'a self, edges: &'a [GraphEdge], node: usize,
    ) -> impl Iterator<Item = &'a GraphEdge> + Clone + 'a {
        self.indices[self.head[node]..self.head[node + 1]].iter().map(move |&i| &edges[i])
    }

    pub(crate) fn listener<'a>(&'a self, edges: &'a [GraphEdge]) -> impl Iterator<Item = &'a GraphEdge> + 'a {
        self.to(edges, self.head.len() - 2)
    }
}

/// Pre-allocated scratch buffers for zero-allocation schedule rebuilds.
pub(crate) struct TopologyScratch {
    upstream: Vec<bool>,
    muted_by_cycle: Vec<bool>,
    pub(crate) is_cycle_delay: Vec<bool>,
    pub(crate) cycle_delays: Vec<u32>,
    pub(crate) topo_order: Vec<u32>,
    /// Leading entries of `topo_order` that the listener's params depend on.
    pub(crate) listener_prefix: usize,
    // CSR forward & reverse adjacency:
    adj_head: Vec<usize>,
    adj_to: Vec<u32>,
    pub(crate) incoming: Incoming,
    // Iterative Tarjan SCC state:
    index: Vec<u32>,
    lowlink: Vec<u32>,
    scc_id: Vec<u32>,
    tarjan_stack: Vec<u32>,
    dfs_stack: Vec<(u32, usize)>,
    // Reverse BFS & Kahn queue:
    queue: Vec<u32>,
    in_degree: Vec<u32>,
}

impl TopologyScratch {
    pub(crate) fn new(max_nodes: usize, max_edges: usize) -> Self {
        Self {
            upstream: vec![false; max_nodes],
            muted_by_cycle: vec![false; max_nodes],
            is_cycle_delay: vec![false; max_nodes],
            cycle_delays: Vec::with_capacity(max_nodes),
            topo_order: Vec::with_capacity(max_nodes),
            listener_prefix: 0,
            adj_head: vec![0; max_nodes + 1],
            adj_to: Vec::with_capacity(max_edges),
            incoming: Incoming {
                head: vec![0; max_nodes + 2],
                indices: Vec::with_capacity(max_edges),
            },
            index: vec![u32::MAX; max_nodes],
            lowlink: vec![0; max_nodes],
            scc_id: vec![u32::MAX; max_nodes],
            tarjan_stack: Vec::with_capacity(max_nodes),
            dfs_stack: Vec::with_capacity(max_nodes),
            queue: Vec::with_capacity(max_nodes),
            in_degree: vec![0; max_nodes],
        }
    }
}

#[inline]
pub(crate) fn edge_dst_node(target: EdgeTarget) -> Option<NodeId> {
    match target {
        EdgeTarget::NodeInput { node, .. } | EdgeTarget::Param { node, .. } => Some(node),
        EdgeTarget::Listener { .. } => None,
    }
}

/// Rebuild pull-reachability, Tarjan SCC cycle rules, and Kahn topological schedule (`O(V + E)`).
pub(crate) fn rebuild_schedule(nodes: &mut [Option<Box<GraphNode>>], edges: &[GraphEdge], sc: &mut TopologyScratch) {
    sc.muted_by_cycle.fill(false);
    sc.is_cycle_delay.fill(false);
    sc.cycle_delays.clear();
    sc.build_adjacency(nodes, edges);
    sc.mark_upstream(nodes, edges, false);
    sc.mark_cycles(nodes, edges, false);

    // Cut outgoing edges from cycle delays. If a mixed SCC still contains a zero-delay
    // cycle, mute only that cycle, preserving downstream nodes with other valid inputs.
    sc.sort();
    if sc.in_degree.iter().any(|&count| count > 0) {
        sc.mark_cycles(nodes, edges, true);
        sc.sort();
    }

    // Listener dependencies are closed under "feeds", so moving them first preserves
    // topological order. A cycle delay already has its output at the start of the block.
    sc.listener_prefix = 0;
    if sc.incoming.listener(edges).next().is_some() {
        sc.mark_upstream(nodes, edges, true);
        sc.queue.clear();
        for wanted in [true, false] {
            for &id in &sc.topo_order {
                if sc.upstream[id as usize] == wanted {
                    sc.queue.push(id);
                }
            }
            if wanted {
                sc.listener_prefix = sc.queue.len();
            }
        }
        std::mem::swap(&mut sc.topo_order, &mut sc.queue);
    }

    // Muted nodes are outside the schedule, so silence their outputs immediately.
    for (i, slot) in nodes.iter_mut().enumerate() {
        if sc.muted_by_cycle[i] {
            if let Some(node) = slot {
                for out in &mut node.outputs {
                    out.silence(1);
                }
            }
        }
    }
}

impl TopologyScratch {
    fn build_adjacency(&mut self, nodes: &[Option<Box<GraphNode>>], edges: &[GraphEdge]) {
        let n = nodes.len();
        let endpoints = |edge: &GraphEdge| {
            let from = edge.src_node.0 as usize;
            nodes.get(from)?.as_ref()?;
            let to = match edge_dst_node(edge.target) {
                Some(id) => {
                    let i = id.0 as usize;
                    nodes.get(i)?.as_ref()?;
                    i
                }
                None => n,
            };
            Some((from, to))
        };
        // Build cumulative row ends, then fill backwards to turn the ends into starts.
        // Listener inputs have no destination node and belong only in the reverse index.
        self.adj_head.fill(0);
        self.incoming.head.fill(0);
        for (u, v) in edges.iter().filter_map(endpoints) {
            if v < n {
                self.adj_head[u] += 1;
            }
            self.incoming.head[v] += 1;
        }
        for head in [&mut self.adj_head, &mut self.incoming.head] {
            for i in 1..head.len() {
                head[i] += head[i - 1];
            }
        }
        self.adj_to.resize(self.adj_head[n], 0);
        self.incoming.indices.resize(self.incoming.head[n + 1], 0);
        for (i, edge) in edges.iter().enumerate().rev() {
            let Some((u, v)) = endpoints(edge) else { continue };
            if v < n {
                self.adj_head[u] -= 1;
                self.adj_to[self.adj_head[u]] = v as u32;
            }
            self.incoming.head[v] -= 1;
            self.incoming.indices[self.incoming.head[v]] = i;
        }
    }

    /// Reverse BFS from all sinks and active sources, or just the listener.
    fn mark_upstream(&mut self, nodes: &[Option<Box<GraphNode>>], edges: &[GraphEdge], listener_only: bool) {
        self.upstream.fill(false);
        self.queue.clear();
        if !listener_only {
            for (i, slot) in nodes.iter().enumerate() {
                if let Some(node) = slot {
                    // Scheduled sources must deliver their ended events even when disconnected.
                    if node.kind.is_sink() || node.kind.is_active_scheduled_source() {
                        self.upstream[i] = true;
                        self.queue.push(i as u32);
                    }
                }
            }
        }
        for edge in self.incoming.listener(edges) {
            let source = edge.src_node.0;
            if !self.upstream[source as usize] {
                self.upstream[source as usize] = true;
                self.queue.push(source);
            }
        }
        let mut head = 0;
        while head < self.queue.len() {
            let v = self.queue[head] as usize;
            head += 1;
            if self.is_cycle_delay[v] {
                continue;
            }
            for edge in self.incoming.to(edges, v) {
                let source = edge.src_node.0;
                if !self.upstream[source as usize] {
                    self.upstream[source as usize] = true;
                    self.queue.push(source);
                }
            }
        }
    }

    fn discover(&mut self, node: usize, next: &mut u32) {
        self.index[node] = *next;
        self.lowlink[node] = *next;
        *next += 1;
        self.tarjan_stack.push(node as u32);
        let first = if self.is_cycle_delay[node] { node + 1 } else { node };
        self.dfs_stack.push((node as u32, self.adj_head[first]));
    }

    /// Iterative Tarjan on the full reachable graph, then only on nodes blocked by
    /// residual cycles. Kahn leaves a positive in-degree exactly on those blocked nodes.
    fn mark_cycles(&mut self, nodes: &[Option<Box<GraphNode>>], edges: &[GraphEdge], residual: bool) {
        const UNVISITED: u32 = u32::MAX;
        self.index.fill(UNVISITED);
        self.scc_id.fill(UNVISITED);
        self.tarjan_stack.clear();
        self.dfs_stack.clear();
        let mut next = 0;
        let included = |sc: &Self, v: usize| {
            if residual { sc.in_degree[v] > 0 } else { sc.upstream[v] }
        };
        for start in 0..nodes.len() {
            if !included(self, start) || self.index[start] != UNVISITED {
                continue;
            }
            self.discover(start, &mut next);
            while let Some(&mut (node, ref mut edge)) = self.dfs_stack.last_mut() {
                let u = node as usize;
                if *edge < self.adj_head[u + 1] {
                    let v = self.adj_to[*edge] as usize;
                    *edge += 1;
                    if !included(self, v) {
                        continue;
                    }
                    if self.index[v] == UNVISITED {
                        self.discover(v, &mut next);
                    } else if self.scc_id[v] == UNVISITED {
                        // A discovered vertex without a component is still on the stack.
                        self.lowlink[u] = self.lowlink[u].min(self.index[v]);
                    }
                    continue;
                }
                self.dfs_stack.pop();
                if let Some(&(parent, _)) = self.dfs_stack.last() {
                    let p = parent as usize;
                    self.lowlink[p] = self.lowlink[p].min(self.lowlink[u]);
                }
                if self.lowlink[u] == self.index[u] {
                    self.finish_component(nodes, edges, node, residual);
                }
            }
        }
    }

    fn finish_component(
        &mut self, nodes: &[Option<Box<GraphNode>>], edges: &[GraphEdge], root: u32, residual: bool,
    ) {
        // A completed component is the stack suffix up to and including its root.
        let mut start = self.tarjan_stack.len();
        while start > 0 {
            start -= 1;
            let member = self.tarjan_stack[start];
            self.scc_id[member as usize] = root;
            if member == root { break; }
        }
        let members = &self.tarjan_stack[start..];
        let r = root as usize;
        let cyclic = members.len() > 1 || (!self.is_cycle_delay[r]
            && self.adj_to[self.adj_head[r]..self.adj_head[r + 1]].contains(&root));
        if cyclic {
            let before = self.cycle_delays.len();
            if !residual {
                // In a cyclic SCC every node has an outgoing edge within it. A DelayNode
                // breaks the cycle only if it also has an incoming audio edge from it,
                // not just modulation of delayTime. Keep Tarjan pop order for pre-emission.
                for &member in members.iter().rev() {
                    let v = member as usize;
                    if nodes[v].as_ref().is_some_and(|node| node.kind.is_delay())
                        && self.incoming.to(edges, v).any(|edge| {
                            matches!(edge.target, EdgeTarget::NodeInput { .. })
                                && self.scc_id[edge.src_node.0 as usize] == root
                        })
                    {
                        self.is_cycle_delay[v] = true;
                        self.cycle_delays.push(member);
                    }
                }
            }
            if self.cycle_delays.len() == before {
                for &member in members {
                    self.muted_by_cycle[member as usize] = true;
                }
            }
        }
        self.tarjan_stack.truncate(start);
    }

    /// Kahn's queue is also the resulting schedule. Ignore muted nodes and edges
    /// leaving delays whose output is read before the schedule.
    fn sort(&mut self) {
        self.topo_order.clear();
        self.in_degree.fill(0);
        for u in 0..self.upstream.len() {
            if !self.upstream[u] || self.muted_by_cycle[u] || self.is_cycle_delay[u] {
                continue;
            }
            for &to in &self.adj_to[self.adj_head[u]..self.adj_head[u + 1]] {
                let v = to as usize;
                if self.upstream[v] && !self.muted_by_cycle[v] {
                    self.in_degree[v] += 1;
                }
            }
        }
        for v in 0..self.upstream.len() {
            if self.upstream[v] && !self.muted_by_cycle[v] && self.in_degree[v] == 0 {
                self.topo_order.push(v as u32);
            }
        }
        let mut head = 0;
        while head < self.topo_order.len() {
            let u = self.topo_order[head] as usize;
            head += 1;
            if self.is_cycle_delay[u] { continue; }
            for &to in &self.adj_to[self.adj_head[u]..self.adj_head[u + 1]] {
                let v = to as usize;
                if self.in_degree[v] > 0 {
                    self.in_degree[v] -= 1;
                    if self.in_degree[v] == 0 {
                        self.topo_order.push(to);
                    }
                }
            }
        }
    }
}
