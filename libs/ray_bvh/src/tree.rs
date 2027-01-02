//! The binned-SAH build shared by every variant: primitive bounds in, threaded nodes out.

use makepad_draw::*;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Aabb {
    pub min: Vec3f,
    pub max: Vec3f,
}

impl Aabb {
    pub fn empty() -> Self {
        Self {
            min: vec3f(f32::INFINITY, f32::INFINITY, f32::INFINITY),
            max: vec3f(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY),
        }
    }
    pub fn grow(&mut self, p: Vec3f) {
        self.min = vec3f(self.min.x.min(p.x), self.min.y.min(p.y), self.min.z.min(p.z));
        self.max = vec3f(self.max.x.max(p.x), self.max.y.max(p.y), self.max.z.max(p.z));
    }
    pub fn union(&mut self, o: &Aabb) {
        self.grow(o.min);
        self.grow(o.max);
    }
    fn area(&self) -> f32 {
        if self.max.x < self.min.x {
            return 0.0;
        }
        let d = self.max - self.min;
        2.0 * (d.x * d.y + d.y * d.z + d.z * d.x)
    }
    fn axis(&self, a: usize) -> (f32, f32) {
        match a {
            0 => (self.min.x, self.max.x),
            1 => (self.min.y, self.max.y),
            _ => (self.min.z, self.max.z),
        }
    }
}

#[derive(Clone, Debug)]
enum Node2 {
    Leaf { bounds: Aabb, first: u32, count: u32 },
    Inner { bounds: Aabb, left: u32, right: u32 },
}

impl Node2 {
    fn bounds(&self) -> &Aabb {
        match self {
            Node2::Leaf { bounds, .. } | Node2::Inner { bounds, .. } => bounds,
        }
    }
}

/// One flattened, threaded node (see module docs).
#[derive(Clone, Copy, Debug)]
pub struct FlatNode {
    pub min: [f32; 3],
    /// < 0: leaf code; >= 0: interior.
    pub code: f32,
    pub max: [f32; 3],
    /// Interior: DFS index to jump to on miss. Leaf: first triangle index.
    pub skip: f32,
}

/// Leaf code helper (shared with the shader's decode).
pub fn leaf_code(count: u32) -> f32 {
    debug_assert!((1..=8).contains(&count));
    -(count as f32)
}

/// A finished build: the threaded nodes and the order their leaves index primitives in.
pub(crate) struct Tree {
    pub nodes: Vec<FlatNode>,
    /// NEW primitive index → ORIGINAL primitive index.
    pub order: Vec<u32>,
    pub bounds: Aabb,
    pub max_depth: u32,
}

impl Tree {
    /// Build over one bounding box per primitive.
    pub fn build(boxes: &[Aabb]) -> Tree {
        let n = boxes.len();
        if n == 0 {
            return Tree { nodes: Vec::new(), order: Vec::new(), bounds: Aabb::empty(), max_depth: 0 };
        }
        let cents: Vec<Vec3f> = boxes.iter().map(|b| (b.min + b.max) * 0.5).collect();
        let mut order: Vec<u32> = (0..n as u32).collect();
        let mut nodes2: Vec<Node2> = Vec::with_capacity(2 * n / 3 + 1);
        let mut max_depth = 0;
        build2(boxes, &cents, &mut order, 0, n, &mut nodes2, 0, &mut max_depth);
        // Flatten to DFS order with skip links.
        let mut nodes = Vec::with_capacity(nodes2.len());
        flatten(&nodes2, 0, &mut nodes);
        Tree { nodes, order, bounds: *nodes2[0].bounds(), max_depth }
    }
}

/// Pack nodes into texels (2 per node, 4 floats each).
pub fn node_texels(nodes: &[FlatNode]) -> Vec<f32> {
    let mut out = Vec::with_capacity(nodes.len() * 8);
    for nd in nodes {
        out.extend([nd.min[0], nd.min[1], nd.min[2], nd.code]);
        out.extend([nd.max[0], nd.max[1], nd.max[2], nd.skip]);
    }
    out
}

/// The same tree with the children of every node in the order a ray whose direction has the
/// signs `sx` and `sz` meets them, so that a near hit shortens it early. The leaves index the
/// same primitives.
pub fn nodes_facing(nodes: &[FlatNode], sx: f32, sz: f32) -> Vec<FlatNode> {
    let end = |i: usize| if nodes[i].code < 0.0 { i + 1 } else { nodes[i].skip as usize };
    let ahead = |i: usize| (nodes[i].min[0] + nodes[i].max[0]) * sx + (nodes[i].min[2] + nodes[i].max[2]) * sz;
    let mut out = Vec::with_capacity(nodes.len());
    let mut open = Vec::new();
    if !nodes.is_empty() { open.push(0); }
    while let Some(i) = open.pop() {
        let mut node = nodes[i];
        if node.code >= 0.0 {
            // A subtree is as long in any order.
            node.skip = (out.len() + end(i) - i) as f32;
            let (left, right) = (i + 1, end(i + 1));
            let (near, far) = if ahead(right) < ahead(left) { (right, left) } else { (left, right) };
            open.push(far);
            open.push(near);
        }
        out.push(node);
    }
    out
}

/// Emit `n2`'s subtree in DFS order; a node's `skip` is wherever the DFS
/// lands after the whole subtree.
fn flatten(nodes2: &[Node2], n2: u32, out: &mut Vec<FlatNode>) {
    let at = out.len();
    let b = *nodes2[n2 as usize].bounds();
    out.push(FlatNode { min: [b.min.x, b.min.y, b.min.z], code: 0.0, max: [b.max.x, b.max.y, b.max.z], skip: 0.0 });
    match &nodes2[n2 as usize] {
        Node2::Leaf { first, count, .. } => {
            out[at].code = leaf_code(*count);
            out[at].skip = *first as f32;
        }
        Node2::Inner { left, right, .. } => {
            out[at].code = 1.0;
            let (left, right) = (*left, *right);
            flatten(nodes2, left, out);
            flatten(nodes2, right, out);
        }
    }
    if out[at].code >= 0.0 {
        out[at].skip = out.len() as f32;
    }
}

const BINS: usize = 12;
const LEAF_MAX: usize = 4;
const MAX_DEPTH2: u32 = 40;

#[allow(clippy::too_many_arguments)]
fn build2(
    boxes: &[Aabb],
    cents: &[Vec3f],
    order: &mut [u32],
    start: usize,
    end: usize,
    nodes: &mut Vec<Node2>,
    depth: u32,
    max_depth: &mut u32,
) -> u32 {
    *max_depth = (*max_depth).max(depth);
    let mut bounds = Aabb::empty();
    let mut cbounds = Aabb::empty();
    for &i in &order[start..end] {
        bounds.union(&boxes[i as usize]);
        cbounds.grow(cents[i as usize]);
    }
    let count = end - start;
    if count <= LEAF_MAX || depth >= MAX_DEPTH2 {
        return leaf_chain(nodes, start, end, bounds, order, boxes);
    }
    // Binned SAH over the widest centroid axis.
    let ext = cbounds.max - cbounds.min;
    let axis = if ext.x >= ext.y && ext.x >= ext.z { 0 } else if ext.y >= ext.z { 1 } else { 2 };
    let (cmin, cmax) = cbounds.axis(axis);
    if cmax <= cmin {
        // All centroids coincide: median split keeps the tree finite.
        let mid = (start + end) / 2;
        let id = nodes.len() as u32;
        nodes.push(Node2::Inner { bounds, left: 0, right: 0 });
        let l = build2(boxes, cents, order, start, mid, nodes, depth + 1, max_depth);
        let r = build2(boxes, cents, order, mid, end, nodes, depth + 1, max_depth);
        nodes[id as usize] = Node2::Inner { bounds, left: l, right: r };
        return id;
    }
    let scale = BINS as f32 / (cmax - cmin);
    let bin_of = |i: u32| -> usize {
        let c = match axis {
            0 => cents[i as usize].x,
            1 => cents[i as usize].y,
            _ => cents[i as usize].z,
        };
        (((c - cmin) * scale) as usize).min(BINS - 1)
    };
    let mut bin_box = [Aabb::empty(); BINS];
    let mut bin_cnt = [0usize; BINS];
    for &i in &order[start..end] {
        let b = bin_of(i);
        bin_box[b].union(&boxes[i as usize]);
        bin_cnt[b] += 1;
    }
    // Sweep from the right for suffix costs, then from the left.
    let mut right_area = [0.0f32; BINS];
    let mut right_cnt = [0usize; BINS];
    let mut acc = Aabb::empty();
    let mut cnt = 0;
    for b in (1..BINS).rev() {
        acc.union(&bin_box[b]);
        cnt += bin_cnt[b];
        right_area[b] = acc.area();
        right_cnt[b] = cnt;
    }
    let mut best = (f32::INFINITY, 0usize);
    let mut acc = Aabb::empty();
    let mut cnt = 0;
    for b in 0..BINS - 1 {
        acc.union(&bin_box[b]);
        cnt += bin_cnt[b];
        if cnt == 0 || right_cnt[b + 1] == 0 {
            continue;
        }
        let cost = acc.area() * cnt as f32 + right_area[b + 1] * right_cnt[b + 1] as f32;
        if cost < best.0 {
            best = (cost, b);
        }
    }
    let leaf_cost = bounds.area() * count as f32;
    if best.0 == f32::INFINITY || (best.0 >= leaf_cost && count <= 8) {
        return leaf_chain(nodes, start, end, bounds, order, boxes);
    }
    // Partition.
    let split_bin = best.1;
    let mut lo = start;
    let mut hi = end;
    while lo < hi {
        if bin_of(order[lo]) <= split_bin {
            lo += 1;
        } else {
            hi -= 1;
            order.swap(lo, hi);
        }
    }
    let mid = lo;
    if mid == start || mid == end {
        return leaf_chain(nodes, start, end, bounds, order, boxes);
    }
    let id = nodes.len() as u32;
    nodes.push(Node2::Inner { bounds, left: 0, right: 0 });
    let l = build2(boxes, cents, order, start, mid, nodes, depth + 1, max_depth);
    let r = build2(boxes, cents, order, mid, end, nodes, depth + 1, max_depth);
    nodes[id as usize] = Node2::Inner { bounds, left: l, right: r };
    id
}

/// Chop a forced leaf range into leaves of ≤ 8 (depth cap fallback).
fn leaf_chain(
    nodes: &mut Vec<Node2>,
    s: usize,
    e: usize,
    bounds: Aabb,
    order: &[u32],
    boxes: &[Aabb],
) -> u32 {
    if e - s <= 8 {
        nodes.push(Node2::Leaf { bounds, first: s as u32, count: (e - s) as u32 });
        return (nodes.len() - 1) as u32;
    }
    let id = nodes.len() as u32;
    nodes.push(Node2::Inner { bounds, left: 0, right: 0 });
    let mid = (s + e) / 2;
    let mut lb = Aabb::empty();
    let mut rb = Aabb::empty();
    for &i in &order[s..mid] {
        lb.union(&boxes[i as usize]);
    }
    for &i in &order[mid..e] {
        rb.union(&boxes[i as usize]);
    }
    let l = leaf_chain(nodes, s, mid, lb, order, boxes);
    let r = leaf_chain(nodes, mid, e, rb, order, boxes);
    nodes[id as usize] = Node2::Inner { bounds, left: l, right: r };
    id
}
