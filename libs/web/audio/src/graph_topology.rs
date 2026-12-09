//! Pull-reachability, iterative Tarjan SCC cycle rules and the Kahn topological schedule of an
//! [`crate::graph::AudioGraph`], rebuilt into preallocated scratch when its topology changes.

use crate::graph_node::{EdgeTarget, GraphEdge, GraphNode, NodeId};

/// Pre-allocated scratch buffers for zero-allocation schedule rebuilds.
pub(crate) struct TopologyScratch {
    pub(crate) reachable: Vec<bool>,
    pub(crate) muted_by_cycle: Vec<bool>,
    pub(crate) is_cycle_delay: Vec<bool>,
    pub(crate) cycle_delays: Vec<u32>,
    pub(crate) topo_order: Vec<u32>,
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
    pub(crate) fn new(max_nodes: usize, max_edges: usize) -> Self {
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

#[inline]
pub(crate) fn edge_dst_node(target: EdgeTarget) -> NodeId {
    match target {
        EdgeTarget::NodeInput { node, .. } | EdgeTarget::Param { node, .. } => node,
    }
}

/// Rebuild pull-reachability, Tarjan SCC cycle rules, and Kahn topological schedule (`O(V + E)`).
pub(crate) fn rebuild_schedule(nodes: &mut [Option<Box<GraphNode>>], edges: &[GraphEdge], sc: &mut TopologyScratch) {
    let n = nodes.len();

    sc.reachable.fill(false);
    sc.muted_by_cycle.fill(false);
    sc.is_cycle_delay.fill(false);
    sc.cycle_delays.clear();
    sc.topo_order.clear();

    // 1. Build forward & reverse CSR adjacency arrays without allocating.
    sc.adj_head.fill(0);
    sc.rev_head.fill(0);
    for e in edges {
        let u = e.src_node.0 as usize;
        let v = edge_dst_node(e.target).0 as usize;
        if u < n && v < n && nodes[u].is_some() && nodes[v].is_some() {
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
    for e in edges {
        let u = e.src_node.0 as usize;
        let v = edge_dst_node(e.target).0 as usize;
        if u < n && v < n && nodes[u].is_some() && nodes[v].is_some() {
            let pos = sc.adj_head[u] + sc.in_degree[u] as usize;
            sc.adj_to[pos] = v as u32;
            sc.adj_is_audio[pos] = matches!(e.target, EdgeTarget::NodeInput { .. });
            sc.in_degree[u] += 1;
        }
    }
    sc.in_degree.fill(0);
    for e in edges {
        let u = e.src_node.0 as usize;
        let v = edge_dst_node(e.target).0 as usize;
        if u < n && v < n && nodes[u].is_some() && nodes[v].is_some() {
            let pos = sc.rev_head[v] + sc.in_degree[v] as usize;
            sc.rev_from[pos] = u as u32;
            sc.in_degree[v] += 1;
        }
    }

    // 2. Pull-reachability: reverse BFS from Destination(0), Analyser, MediaStreamDest,
    // and any active scheduled sources (so onended always fires accurately).
    sc.queue.clear();
    for (i, slot) in nodes.iter().enumerate() {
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
        if nodes[start].is_none() || !sc.reachable[start] || sc.index[start] != UNVISITED {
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
                            let is_d = nodes[mi]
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
            if nodes[v].is_some()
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
        // If a zero-delay sub-cycle remained inside a mixed SCC, mute ONLY nodes that belong to
        // an actual zero-delay cycle (preserving downstream nodes with independent valid inputs),
        // then re-sort.
        let found_residual_cycle = mark_residual_cycles(nodes, sc);
        if !found_residual_cycle {
            break;
        }
    }

    // Zero outputs of any muted-by-cycle nodes right away.
    for (i, slot) in nodes.iter_mut().enumerate() {
        if sc.muted_by_cycle[i] {
            if let Some(nd) = slot {
                for out in &mut nd.outputs {
                    out.silence(1);
                }
            }
        }
    }
}

/// Find actual cyclic SCCs among Kahn-blocked nodes (`in_degree > 0`) when outgoing edges of
/// `is_cycle_delay` nodes are cut, and mark only those cyclic nodes as `muted_by_cycle`.
fn mark_residual_cycles(nodes: &[Option<Box<GraphNode>>], sc: &mut TopologyScratch) -> bool {
    let n = nodes.len();
    let has_blocked = (0..n).any(|v| {
        nodes[v].is_some() && sc.reachable[v] && !sc.muted_by_cycle[v] && sc.in_degree[v] > 0
    });
    if !has_blocked {
        return false;
    }
    const UNVISITED: u32 = u32::MAX;
    sc.index.fill(UNVISITED);
    sc.lowlink.fill(0);
    sc.on_stack.fill(false);
    sc.tarjan_stack.clear();
    sc.dfs_stack.clear();
    let mut next_idx = 0u32;
    let mut found = false;

    for start in 0..n {
        if nodes[start].is_none()
            || !sc.reachable[start]
            || sc.muted_by_cycle[start]
            || sc.in_degree[start] == 0
            || sc.index[start] != UNVISITED
        {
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
                if sc.is_cycle_delay[uu] {
                    continue;
                }
                let v = sc.adj_to[e_pos] as usize;
                if nodes[v].is_none()
                    || !sc.reachable[v]
                    || sc.muted_by_cycle[v]
                    || sc.in_degree[v] == 0
                {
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
                    sc.lowlink[parent as usize] = sc.lowlink[parent as usize].min(sc.lowlink[uu]);
                }
                if sc.lowlink[uu] == sc.index[uu] {
                    sc.scc_members.clear();
                    while let Some(w) = sc.tarjan_stack.pop() {
                        sc.on_stack[w as usize] = false;
                        sc.scc_members.push(w);
                        if w == u {
                            break;
                        }
                    }
                    let is_cyclic = if sc.scc_members.len() > 1 {
                        true
                    } else {
                        let w = sc.scc_members[0] as usize;
                        !sc.is_cycle_delay[w]
                            && (sc.adj_head[w]..sc.adj_head[w + 1])
                                .any(|k| sc.adj_to[k] as usize == w)
                    };
                    if is_cyclic {
                        found = true;
                        for &m in &sc.scc_members {
                            sc.muted_by_cycle[m as usize] = true;
                        }
                    }
                }
            }
        }
    }
    found
}
