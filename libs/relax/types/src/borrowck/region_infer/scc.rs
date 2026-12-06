// ported from N:rustc_data_structures/src/graph/scc/mod.rs @8d1a764
use crate::borrowck::constraints::graph::{CsrGraph, CsrSuccessors};
use crate::borrowck::constraints::{ConstraintSccIndex, RegionVid};
use crate::borrowck::handle_placeholders::{RegionTracker, SccAnnotations};
/// The successors of SCC `s` are `scc_targets[scc_starts[s]..scc_starts[s + 1]]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConstraintSccs { scc_indices: Vec<u32>, scc_starts: Vec<u32>, scc_targets: Vec<ConstraintSccIndex> }
/// The SCC graph reversed, in compressed sparse rows: the SCCs that have `s` as a successor are
/// `sources[starts[s]..starts[s + 1]]`, in increasing order. Two allocations for any SCC count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReverseSccs { starts: Vec<u32>, sources: Vec<u32> }
impl ReverseSccs {
    pub fn num_sccs(&self) -> usize { self.starts.len() - 1 }
    pub fn predecessors(&self, scc: ConstraintSccIndex) -> &[ConstraintSccIndex] {
        let scc = scc as usize;
        &self.sources[self.starts[scc] as usize..self.starts[scc + 1] as usize]
    }
}
impl ConstraintSccs {
    pub fn new_with_annotation(graph: &CsrGraph, annotations: &mut SccAnnotations<'_>) -> Self {
        SccsConstruction::construct(graph, annotations)
    }
    /// The SCCs of a graph without constraints, in the numbering the construction gives it: every
    /// node is alone in its SCC, numbered in node order, except that `'static` (whose successors
    /// are all the nodes) completes last, after every other node. O(nodes), no walk.
    pub fn singletons_with_static(num_nodes: usize, fr_static: RegionVid) -> Self {
        let fr_static = fr_static as usize;
        if fr_static >= num_nodes {
            return Self { scc_indices: (0..num_nodes as u32).collect(), scc_starts: vec![0; num_nodes + 1], scc_targets: Vec::new() };
        }
        let last = num_nodes - 1;
        let scc_indices = (0..num_nodes).map(|r| match r.cmp(&fr_static) {
            std::cmp::Ordering::Less => r, std::cmp::Ordering::Equal => last, std::cmp::Ordering::Greater => r - 1,
        } as u32).collect();
        let mut scc_starts = vec![0u32; num_nodes + 1];
        scc_starts[num_nodes] = last as u32;
        Self { scc_indices, scc_starts, scc_targets: (0..last as u32).collect() }
    }
    pub fn num_vars(&self) -> usize { self.scc_indices.len() }
    #[inline]
    pub fn scc(&self, r: RegionVid) -> ConstraintSccIndex { self.scc_indices[r as usize] }
    pub fn num_sccs(&self) -> usize { self.scc_starts.len() - 1 }
    pub fn all_sccs(&self) -> std::ops::Range<ConstraintSccIndex> { 0..self.num_sccs() as ConstraintSccIndex }
    #[inline]
    pub fn successors(&self, scc: ConstraintSccIndex) -> &[ConstraintSccIndex] {
        let scc = scc as usize;
        &self.scc_targets[self.scc_starts[scc] as usize..self.scc_starts[scc + 1] as usize]
    }
    /// A counting sort of the SCC edges by target: O(SCCs + SCC edges).
    pub fn reverse(&self) -> ReverseSccs {
        let n = self.num_sccs();
        let mut starts = vec![0u32; n + 1];
        for &t in &self.scc_targets { starts[t as usize + 1] += 1; }
        for i in 0..n { starts[i + 1] += starts[i]; }
        let mut sources = vec![0u32; self.scc_targets.len()];
        // `starts[t]` is the fill cursor of `t`: it ends at the start of `t + 1`.
        for s in self.all_sccs() {
            for &t in self.successors(s) { let t = t as usize; sources[starts[t] as usize] = s; starts[t] += 1; }
        }
        starts.copy_within(0..n, 1);
        starts[0] = 0;
        ReverseSccs { starts, sources }
    }
}
struct SccsConstruction<'c, 'a, 'd>
{
    graph: &'c CsrGraph,
    node_states: Vec<NodeState>,
    node_stack: Vec<usize>,
    successors_stack: Vec<usize>,
    seen_stamp: Vec<u32>,
    stamp: u32,
    scc_starts: Vec<u32>,
    scc_targets: Vec<ConstraintSccIndex>,
    annotations: &'a mut SccAnnotations<'d>,
}
#[derive(Copy, Clone, Debug)]
enum NodeState {
    NotVisited,
    BeingVisited { depth: usize, annotation: RegionTracker },
    InCycle { scc_index: usize, annotation: RegionTracker },
    InCycleWith { parent: usize },
}
#[derive(Copy, Clone, Debug)]
enum WalkReturn {
    Cycle { min_depth: usize, annotation: RegionTracker },
    Complete { scc_index: usize, annotation: RegionTracker },
}
impl<'c, 'a, 'd> SccsConstruction<'c, 'a, 'd>
{
    fn construct(graph: &'c CsrGraph, annotations: &'a mut SccAnnotations<'d>) -> ConstraintSccs {
        let num_nodes = graph.num_nodes();
        assert!(num_nodes < u32::MAX as usize, "region count exceeds u32");
        let mut this = Self {
            graph,
            node_states: vec![NodeState::NotVisited; num_nodes],
            node_stack: Vec::with_capacity(num_nodes),
            successors_stack: Vec::new(),
            scc_starts: vec![0],
            scc_targets: Vec::new(),
            seen_stamp: vec![0; num_nodes],
            stamp: 0,
            annotations,
        };
        let scc_indices = (0..num_nodes)
            .map(|node| match this.start_walk_from(node) {
                WalkReturn::Complete { scc_index, .. } => scc_index as u32,
                WalkReturn::Cycle { min_depth, .. } => {
                    panic!("`start_walk_node({node:?})` returned cycle with depth {min_depth:?}")
                }
            })
            .collect();
        ConstraintSccs { scc_indices, scc_starts: this.scc_starts, scc_targets: this.scc_targets }
    }
    fn start_walk_from(&mut self, node: usize) -> WalkReturn {
        self.inspect_node(node).unwrap_or_else(|| self.walk_unvisited_node(node))
    }
    fn inspect_node(&mut self, node: usize) -> Option<WalkReturn> {
        Some(match self.find_state(node) {
            NodeState::InCycle { scc_index, annotation } => {
                WalkReturn::Complete { scc_index, annotation }
            }
            NodeState::BeingVisited { depth: min_depth, annotation } => {
                WalkReturn::Cycle { min_depth, annotation }
            }
            NodeState::NotVisited => return None,
            NodeState::InCycleWith { parent } => panic!(
                "`find_state` returned `InCycleWith({parent:?})`, which ought to be impossible"
            ),
        })
    }
    fn find_state(&mut self, mut node: usize) -> NodeState {
        let mut previous_node = node;
        let (root_state, assigned_state) = {
            loop {
                match self.node_states[node] {
                    s @ NodeState::NotVisited => return s,
                    s @ NodeState::InCycle { .. } => break (s, s),
                    s @ NodeState::BeingVisited { depth, .. } => {
                        break (s, NodeState::InCycleWith { parent: self.node_stack[depth] });
                    }
                    NodeState::InCycleWith { parent } => {
                        assert!(node != parent, "Node can not be in cycle with itself");
                        self.node_states[node] = NodeState::InCycleWith { parent: previous_node };
                        previous_node = node;
                        node = parent;
                    }
                }
            }
        };
        loop {
            if previous_node == node {
                return root_state;
            }
            match self.node_states[previous_node] {
                NodeState::InCycleWith { parent: previous } => {
                    node = previous_node;
                    previous_node = previous;
                }
                other => unreachable!("Invalid previous link while compressing cycle: {other:?}"),
            }
            self.node_states[node] = assigned_state;
        }
    }
    fn walk_unvisited_node(&mut self, initial: usize) -> WalkReturn {
        struct VisitingNodeFrame<'g> {
            node: usize,
            successors: Option<CsrSuccessors<'g>>,
            depth: usize,
            min_depth: usize,
            successors_len: usize,
            min_cycle_root: usize,
            successor_node: usize,
            current_component_annotation: RegionTracker,
        }
        let mut successors_stack = core::mem::take(&mut self.successors_stack);
        debug_assert_eq!(successors_stack.len(), 0);
        let mut stack: Vec<VisitingNodeFrame<'_>> = vec![VisitingNodeFrame {
            node: initial,
            depth: 0,
            min_depth: 0,
            successors: None,
            successors_len: 0,
            min_cycle_root: initial,
            successor_node: initial,
            current_component_annotation: self.annotations.new(initial as RegionVid),
        }];
        let mut return_value = None;
        'recurse: while let Some(frame) = stack.last_mut() {
            crate::preempt::point();
            let VisitingNodeFrame {
                node,
                depth,
                successors,
                successors_len,
                min_depth,
                min_cycle_root,
                successor_node,
                current_component_annotation,
            } = frame;
            let node = *node;
            let depth = *depth;
            let successors = match successors {
                Some(successors) => successors,
                None => {
                    debug_assert!(matches!(self.node_states[node], NodeState::NotVisited));
                    self.node_states[node] = NodeState::BeingVisited {
                        depth,
                        annotation: *current_component_annotation,
                    };
                    self.node_stack.push(node);
                    *successors_len = successors_stack.len();
                    successors.get_or_insert(self.graph.successors(node as RegionVid))
                }
            };
            let successors_len = *successors_len;
            let returned_walk =
                return_value.take().into_iter().map(|walk| (*successor_node, Some(walk)));
            let successor_walk = successors.map(|successor_node| {
                let successor_node = successor_node as usize;
                (successor_node, self.inspect_node(successor_node))
            });
            for (successor_node, walk) in returned_walk.chain(successor_walk) {
                match walk {
                    Some(WalkReturn::Cycle {
                        min_depth: successor_min_depth,
                        annotation: successor_annotation,
                    }) => {
                        assert!(successor_min_depth <= depth);
                        if successor_min_depth < *min_depth {
                            *min_depth = successor_min_depth;
                            *min_cycle_root = successor_node;
                        }
                        current_component_annotation.update_scc(&successor_annotation);
                    }
                    Some(WalkReturn::Complete {
                        scc_index: successor_scc_index,
                        annotation: successor_annotation,
                    }) => {
                        successors_stack.push(successor_scc_index);
                        current_component_annotation.update_reachable(&successor_annotation);
                    }
                    None => {
                        let depth = depth + 1;
                        frame.successor_node = successor_node;
                        stack.push(VisitingNodeFrame {
                            node: successor_node,
                            depth,
                            successors: None,
                            successors_len: 0,
                            min_depth: depth,
                            min_cycle_root: successor_node,
                            successor_node,
                            current_component_annotation: self.annotations.new(successor_node as RegionVid),
                        });
                        continue 'recurse;
                    }
                }
            }
            let r = self.node_stack.pop();
            debug_assert_eq!(r, Some(node));
            let frame = stack.pop().unwrap();
            let current_component_annotation = frame.current_component_annotation;
            debug_assert_eq!(frame.node, node);
            debug_assert!(return_value.is_none());
            return_value = Some(if frame.min_depth == depth {
                match &successors_stack[successors_len..] {
                    [] => {}
                    [only] => self.scc_targets.push(*only as ConstraintSccIndex),
                    slice => {
                        self.stamp = self.stamp.checked_add(1).unwrap_or_else(|| { self.seen_stamp.fill(0); 1 });
                        for &i in slice {
                            if self.seen_stamp[i] != self.stamp {
                                self.seen_stamp[i] = self.stamp;
                                self.scc_targets.push(i as ConstraintSccIndex);
                            }
                        }
                    }
                }
                successors_stack.truncate(successors_len);
                let scc_index = self.scc_starts.len() - 1;
                self.scc_starts.push(self.scc_targets.len() as u32);
                self.annotations.annotate_scc(scc_index, current_component_annotation);
                self.node_states[node] =
                    NodeState::InCycle { scc_index, annotation: current_component_annotation };
                WalkReturn::Complete { scc_index, annotation: current_component_annotation }
            } else {
                self.node_states[node] = NodeState::InCycleWith { parent: frame.min_cycle_root };
                WalkReturn::Cycle {
                    min_depth: frame.min_depth,
                    annotation: current_component_annotation,
                }
            });
        }
        self.successors_stack = successors_stack;
        debug_assert_eq!(self.successors_stack.len(), 0);
        return_value.unwrap()
    }
}
