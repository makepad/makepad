//! Graphs: their parts and matrices, shortest paths, trees, centrality, and layouts in the plane and in space.
//!
//! A graph is the expression `graph([vertex, ...], [directed_edge(a, b), undirected_edge(a, b), ...])`, with `{edge_weight: [...]}`
//! after it where edges have lengths. Every function also takes a list of edges such as `[[1, 2], [2, 3]]`.

use super::fft::{count, number, split_options, unknown_option};
use super::linalg::work;
use super::stats::{with_random, Random};
use super::Module;
use crate::cas::or_unevaluated;
use crate::error::{MathsError, Result};
use crate::expr::arith::plus;
use crate::expr::functions::bad;
use crate::expr::numeric::to_real;
use crate::expr::{Env, Expr, Registry};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

type Outcome = Result<Option<Expr>>;

pub const MODULE: Module = Module { register, numeric: &[], derivatives: &[], partials: &[] };

#[derive(Clone, Copy, PartialEq)]
struct Edge {
    from: usize,
    to: usize,
    directed: bool,
}

struct Graph {
    vertices: Vec<Expr>,
    edges: Vec<Edge>,
    /// One for each edge.
    weights: Option<Vec<Expr>>,
}

/// The ends of an edge, and whether it has a direction.
fn edge_ends(e: &Expr) -> Option<(&Expr, &Expr, bool)> {
    match e.as_call() {
        Some(("Rule" | "DirectedEdge", [a, b])) => Some((a, b, true)),
        Some(("TwoWayRule" | "UndirectedEdge", [a, b])) => Some((a, b, false)),
        _ => None,
    }
}

impl Graph {
    fn build(vertices: Vec<Expr>, edges: &[Expr], weights: Option<Vec<Expr>>) -> Result<Graph> {
        let mut g = Graph { vertices: Vec::new(), edges: Vec::with_capacity(edges.len()), weights };
        let mut known: HashMap<Expr, usize> = HashMap::new();
        let mut index = |vertices: &mut Vec<Expr>, v: &Expr| {
            *known.entry(v.clone()).or_insert_with(|| {
                vertices.push(v.clone());
                vertices.len() - 1
            })
        };
        for v in &vertices {
            index(&mut g.vertices, v);
        }
        for e in edges {
            let Some((a, b, directed)) = edge_ends(e) else { return bad(format!("`{e}` is no edge: write [a, b] or undirected_edge(a, b)")) };
            let (from, to) = (index(&mut g.vertices, a), index(&mut g.vertices, b));
            g.edges.push(Edge { from, to, directed });
        }
        if g.weights.as_ref().is_some_and(|w| w.len() != g.edges.len()) {
            return bad("EdgeWeight has a number for each edge");
        }
        Ok(g)
    }

    /// The arguments of `graph(...)`.
    fn from_args(args: &[Expr]) -> Result<Option<Graph>> {
        let (args, options) = split_options(args)?;
        let mut weights = None;
        for (name, value) in options {
            match name {
                "EdgeWeight" => weights = value.items().map(|w| w.into_owned()),
                _ => return unknown_option(name),
            }
        }
        let lists = args.iter().map(|a| a.items().map(|i| i.into_owned())).collect::<Option<Vec<_>>>();
        match lists.as_deref() {
            Some([edges]) => Graph::build(Vec::new(), edges, weights).map(Some),
            Some([vertices, edges]) => Graph::build(vertices.clone(), edges, weights).map(Some),
            _ => Ok(None),
        }
    }

    /// A `graph(...)` or a list of edges.
    fn read(e: &Expr, env: &mut Env) -> Result<Option<Graph>> {
        let g = match e.as_call() {
            Some(("Graph", args)) => Graph::from_args(args)?,
            Some(("List", edges)) if !edges.is_empty() && edges.iter().all(|e| edge_ends(e).is_some()) => Some(Graph::build(Vec::new(), edges, None)?),
            _ => None,
        };
        if let Some(g) = &g {
            env.charge((g.vertices.len() + g.edges.len()) as u64)?;
        }
        Ok(g)
    }

    /// Vertices 1 to `n` with undirected edges between them, counted from 0.
    fn plain(n: usize, edges: Vec<(usize, usize)>, env: &mut Env) -> Result<Expr> {
        env.charge((n + edges.len()) as u64)?;
        let vertices = (1..=n as i64).map(Expr::int).collect();
        Ok(Graph { vertices, edges: edges.into_iter().map(|(from, to)| Edge { from, to, directed: false }).collect(), weights: None }.into_expr())
    }

    fn edge_expr(&self, e: &Edge) -> Expr {
        Expr::call(if e.directed { "DirectedEdge" } else { "UndirectedEdge" }, [self.vertices[e.from].clone(), self.vertices[e.to].clone()])
    }

    fn edge_list(&self) -> Expr {
        Expr::list(self.edges.iter().map(|e| self.edge_expr(e)).collect::<Vec<_>>())
    }

    fn into_expr(self) -> Expr {
        let mut args = vec![Expr::list(self.vertices.clone()), self.edge_list()];
        args.extend(self.weights.map(|w| Expr::rule(Expr::sym("EdgeWeight"), Expr::list(w))));
        Expr::call("Graph", args)
    }

    fn index(&self, v: &Expr) -> Result<usize> {
        self.vertices.iter().position(|x| x == v).ok_or_else(|| MathsError::Argument(format!("`{v}` is no vertex of the graph")))
    }

    fn pairs(&self) -> Vec<(usize, usize)> {
        self.edges.iter().map(|e| (e.from, e.to)).collect()
    }

    /// The lengths of the edges: 1 without weights.
    fn lengths(&self) -> Result<Vec<f64>> {
        let Some(weights) = &self.weights else { return Ok(vec![1.0; self.edges.len()]) };
        let lengths = weights.iter().map(number).collect::<Result<Vec<_>>>()?;
        if lengths.iter().any(|x| *x < 0.0) { bad("paths need weights that are not negative") } else { Ok(lengths) }
    }

    /// For each vertex the ones it leads to, with the edge.
    fn ways(&self) -> Vec<Vec<(usize, usize)>> {
        let mut ways = vec![Vec::new(); self.vertices.len()];
        for (i, e) in self.edges.iter().enumerate().filter(|(_, e)| e.from != e.to) {
            ways[e.from].push((e.to, i));
            if !e.directed {
                ways[e.to].push((e.from, i));
            }
        }
        ways
    }

    /// For each vertex the shortest edge to each vertex that it leads to.
    fn shortest_ways(&self, lengths: &[f64]) -> Vec<Vec<(usize, usize)>> {
        let mut ways = self.ways();
        for w in &mut ways {
            w.sort_by(|a, b| a.0.cmp(&b.0).then(lengths[a.1].total_cmp(&lengths[b.1])));
            w.dedup_by_key(|w| w.0);
        }
        ways
    }

    /// For each vertex the others that share an edge with it, each once.
    fn neighbours(&self) -> Vec<Vec<usize>> {
        let mut all = vec![Vec::new(); self.vertices.len()];
        for e in self.edges.iter().filter(|e| e.from != e.to) {
            all[e.from].push(e.to);
            all[e.to].push(e.from);
        }
        for list in &mut all {
            list.sort_unstable();
            list.dedup();
        }
        all
    }

    fn named(&self, vertices: &[usize]) -> Expr {
        Expr::list(vertices.iter().map(|&v| self.vertices[v].clone()).collect::<Vec<_>>())
    }
}

// Paths

/// What Dijkstra's method finds from one vertex.
struct Reach {
    distance: Vec<f64>,
    /// The vertices before each one on its shortest paths, with the edge.
    before: Vec<Vec<(usize, usize)>>,
    /// The vertices that can be reached, by distance.
    order: Vec<usize>,
}

fn reach(ways: &[Vec<(usize, usize)>], lengths: &[f64], start: usize, env: &mut Env) -> Result<Reach> {
    let n = ways.len();
    work(env, 16 * (n + lengths.len()))?;
    let mut r = Reach { distance: vec![f64::INFINITY; n], before: vec![Vec::new(); n], order: Vec::new() };
    let mut settled = vec![false; n];
    // Doubles that are not negative have the order of their bits.
    let mut open = BinaryHeap::from([Reverse((0u64, start))]);
    r.distance[start] = 0.0;
    while let Some(Reverse((_, v))) = open.pop() {
        if std::mem::replace(&mut settled[v], true) {
            continue;
        }
        r.order.push(v);
        for &(w, edge) in ways[v].iter().filter(|w| !settled[w.0]) {
            let d = r.distance[v] + lengths[edge];
            let slack = 1e-12 * d;
            if d < r.distance[w] - slack {
                r.distance[w] = d;
                r.before[w] = vec![(v, edge)];
                open.push(Reverse((d.to_bits(), w)));
            } else if d <= r.distance[w] + slack {
                r.before[w].push((v, edge));
            }
        }
    }
    Ok(r)
}

impl Reach {
    /// The vertices and the edges of a shortest path; `None` where there is none.
    fn path(&self, to: usize) -> Option<(Vec<usize>, Vec<usize>)> {
        if self.distance[to] == f64::INFINITY {
            return None;
        }
        let (mut vertices, mut edges) = (vec![to], Vec::new());
        let mut at = to;
        while let Some(&(v, edge)) = self.before[at].first() {
            vertices.push(v);
            edges.push(edge);
            at = v;
        }
        vertices.reverse();
        Some((vertices, edges))
    }
}

/// The length of a path as the sum of its weights, exact where they are.
fn path_length(g: &Graph, path: Option<(Vec<usize>, Vec<usize>)>) -> Result<Expr> {
    match (path, &g.weights) {
        (None, _) => Ok(Expr::sym("Infinity")),
        (Some((_, edges)), None) => Ok(Expr::int(edges.len() as i64)),
        (Some((_, edges)), Some(w)) => plus(edges.into_iter().map(|e| w[e].clone())),
    }
}

// Trees, components and orders

/// Sets that grow together.
struct Groups(Vec<usize>);

impl Groups {
    fn new(n: usize) -> Self {
        Groups((0..n).collect())
    }

    fn of(&mut self, mut v: usize) -> usize {
        while self.0[v] != v {
            self.0[v] = self.0[self.0[v]];
            v = self.0[v];
        }
        v
    }

    /// Whether they were apart.
    fn join(&mut self, a: usize, b: usize) -> bool {
        let (a, b) = (self.of(a), self.of(b));
        self.0[a.max(b)] = a.min(b);
        a != b
    }
}

/// Kruskal's method: the shortest edges first, unless their ends already hang together.
fn spanning_tree(g: Graph) -> Result<Graph> {
    let cost: Vec<f64> = match &g.weights {
        Some(w) => w.iter().map(number).collect::<Result<_>>()?,
        None => vec![0.0; g.edges.len()],
    };
    let mut order: Vec<usize> = (0..g.edges.len()).collect();
    order.sort_by(|a, b| cost[*a].total_cmp(&cost[*b]));
    let mut groups = Groups::new(g.vertices.len());
    let mut kept: Vec<usize> = order.into_iter().filter(|&i| groups.join(g.edges[i].from, g.edges[i].to)).collect();
    kept.sort_unstable();
    Ok(Graph { edges: kept.iter().map(|&i| g.edges[i]).collect(), weights: g.weights.map(|w| kept.iter().map(|&i| w[i].clone()).collect()), vertices: g.vertices })
}

/// The largest first, then by their first vertex; the vertices of each in the order of the graph.
fn by_size(group: &[usize]) -> Vec<Vec<usize>> {
    let mut sets: HashMap<usize, Vec<usize>> = HashMap::new();
    group.iter().enumerate().for_each(|(v, g)| sets.entry(*g).or_default().push(v));
    let mut sets: Vec<_> = sets.into_values().collect();
    sets.sort_by_key(|s| (Reverse(s.len()), s[0]));
    sets
}

/// Tarjan's method: the sets of vertices that lead to each other.
fn strong_components(ways: &[Vec<(usize, usize)>]) -> Vec<Vec<usize>> {
    const NEW: usize = usize::MAX;
    let n = ways.len();
    let (mut number, mut low, mut group) = (vec![NEW; n], vec![0; n], vec![NEW; n]);
    let (mut stack, mut next) = (Vec::new(), 0);
    for root in 0..n {
        if number[root] != NEW {
            continue;
        }
        // The vertices being visited, with how many of their ways are done.
        let mut visits = vec![(root, 0)];
        while let Some((v, done)) = visits.last_mut() {
            let v = *v;
            if *done == 0 {
                (number[v], low[v]) = (next, next);
                next += 1;
                stack.push(v);
            }
            if let Some(&(w, _)) = ways[v].get(*done) {
                *done += 1;
                if number[w] == NEW {
                    visits.push((w, 0));
                } else if group[w] == NEW {
                    low[v] = low[v].min(number[w]);
                }
                continue;
            }
            visits.pop();
            if let Some((parent, _)) = visits.last() {
                low[*parent] = low[*parent].min(low[v]);
            }
            if low[v] == number[v] {
                while let Some(w) = stack.pop() {
                    group[w] = v;
                    if w == v {
                        break;
                    }
                }
            }
        }
    }
    by_size(&group)
}

/// Every vertex before the ones it leads to, the first in the graph first; `None` with a circle.
fn topological(g: &Graph) -> Option<Vec<usize>> {
    if g.edges.iter().any(|e| !e.directed || e.from == e.to) {
        return None;
    }
    let ways = g.ways();
    let mut incoming = vec![0; ways.len()];
    ways.iter().flatten().for_each(|w| incoming[w.0] += 1);
    let mut ready: BinaryHeap<Reverse<usize>> = (0..ways.len()).filter(|&v| incoming[v] == 0).map(Reverse).collect();
    let mut order = Vec::new();
    while let Some(Reverse(v)) = ready.pop() {
        order.push(v);
        for w in &ways[v] {
            incoming[w.0] -= 1;
            if incoming[w.0] == 0 {
                ready.push(Reverse(w.0));
            }
        }
    }
    (order.len() == ways.len()).then_some(order)
}

// Centrality

/// The share of time that a walker spends at each vertex who follows an edge with chance `damping` and jumps otherwise.
fn page_rank(g: &Graph, damping: f64, env: &mut Env) -> Result<Vec<f64>> {
    let (ways, n) = (g.ways(), g.vertices.len());
    let mut rank = vec![1.0 / n as f64; n];
    for _ in 0..10_000 {
        work(env, n + 2 * g.edges.len())?;
        // From a vertex without a way out the walker jumps.
        let stuck: f64 = (0..n).filter(|&v| ways[v].is_empty()).map(|v| rank[v]).sum();
        let mut next = vec![(1.0 - damping + damping * stuck) / n as f64; n];
        for (v, w) in ways.iter().enumerate() {
            w.iter().for_each(|w| next[w.0] += damping * rank[v] / ways[v].len() as f64);
        }
        let change: f64 = next.iter().zip(&rank).map(|(a, b)| (a - b).abs()).sum();
        rank = next;
        if change < 1e-15 {
            break;
        }
    }
    Ok(rank)
}

/// Brandes' method: how many shortest paths between others pass each vertex, as shares of all between the same two.
fn betweenness(g: &Graph, env: &mut Env) -> Result<Vec<f64>> {
    let (lengths, n) = (g.lengths()?, g.vertices.len());
    let ways = g.shortest_ways(&lengths);
    let mut passed = vec![0.0; n];
    for start in 0..n {
        let r = reach(&ways, &lengths, start, env)?;
        let mut paths = vec![0.0; n];
        paths[start] = 1.0;
        for &v in &r.order[1..] {
            paths[v] = r.before[v].iter().map(|b| paths[b.0]).sum();
        }
        let mut share = vec![0.0; n];
        for &v in r.order[1..].iter().rev() {
            for b in &r.before[v] {
                share[b.0] += paths[b.0] / paths[v] * (1.0 + share[v]);
            }
            passed[v] += share[v];
        }
    }
    if g.edges.iter().all(|e| !e.directed) {
        // Each pair was seen from both ends.
        passed.iter_mut().for_each(|p| *p *= 0.5);
    }
    Ok(passed)
}

/// For each vertex, how many pairs of its neighbours are neighbours, and how many pairs there are.
fn closed_pairs(g: &Graph, env: &mut Env) -> Result<Vec<(i64, i64)>> {
    let near = g.neighbours();
    let mut marked = vec![false; near.len()];
    let mut out = Vec::with_capacity(near.len());
    for list in &near {
        work(env, list.iter().map(|&w| near[w].len()).sum())?;
        list.iter().for_each(|&w| marked[w] = true);
        let both: usize = list.iter().map(|&w| near[w].iter().filter(|&&x| marked[x]).count()).sum();
        list.iter().for_each(|&w| marked[w] = false);
        let k = list.len() as i64;
        out.push((both as i64 / 2, k * (k - 1) / 2));
    }
    Ok(out)
}

// Layout

type Point<const N: usize> = [f64; N];

fn minus<const N: usize>(a: &Point<N>, b: &Point<N>) -> Point<N> {
    std::array::from_fn(|i| a[i] - b[i])
}

fn square<const N: usize>(a: &Point<N>) -> f64 {
    a.iter().map(|x| x * x).sum()
}

fn add<const N: usize>(a: &mut Point<N>, b: &Point<N>, k: f64) {
    a.iter_mut().zip(b).for_each(|(a, b)| *a += k * b);
}

/// Barnes and Hut's tree: cells of points in the order of a walk that sees each one before its parts.
struct Cells<const N: usize>(Vec<Cell<N>>);

struct Cell<const N: usize> {
    centre: Point<N>,
    points: f64,
    /// 0 for a cell without parts.
    width: f64,
    /// Where the walk goes on past the parts.
    next: usize,
}

impl<const N: usize> Cells<N> {
    fn new(points: &[Point<N>]) -> Self {
        let reach = points.iter().flatten().fold(0.0f64, |m, x| m.max(x.abs()));
        let mut cells = Cells(Vec::with_capacity(2 * points.len()));
        cells.grow(points, &mut (0..points.len()).collect::<Vec<_>>(), [0.0; N], 2.0 * reach, 0);
        cells
    }

    fn grow(&mut self, points: &[Point<N>], ids: &mut [usize], middle: Point<N>, width: f64, depth: u32) {
        let mut centre = [0.0; N];
        ids.iter().for_each(|&i| add(&mut centre, &points[i], 1.0 / ids.len() as f64));
        let at = self.0.len();
        // Points closer than the width of the last cell count as one.
        let whole = ids.len() == 1 || depth == 40;
        self.0.push(Cell { centre, points: ids.len() as f64, width: if whole { 0.0 } else { width }, next: 0 });
        if !whole {
            let part = |i: usize| (0..N).fold(0usize, |p, k| p | usize::from(points[i][k] > middle[k]) << k);
            ids.sort_unstable_by_key(|&i| part(i));
            for ids in ids.chunk_by_mut(|a, b| part(*a) == part(*b)) {
                let p = part(ids[0]);
                let middle = std::array::from_fn(|k| middle[k] + if p >> k & 1 == 1 { 0.25 } else { -0.25 } * width);
                self.grow(points, ids, middle, 0.5 * width, depth + 1);
            }
        }
        self.0[at].next = self.0.len();
    }

    /// The push away from all points: 1 over the distance to each.
    fn push(&self, p: &Point<N>) -> Point<N> {
        let mut force = [0.0; N];
        let mut i = 0;
        while let Some(cell) = self.0.get(i) {
            let d = minus(p, &cell.centre);
            let far = square(&d);
            if cell.width * cell.width < 0.5 * far || cell.width == 0.0 {
                if far > 0.0 {
                    add(&mut force, &d, cell.points / far);
                }
                i = cell.next;
            } else {
                i += 1;
            }
        }
        force
    }
}

/// Distances in edges from one vertex; one more than the longest where there is no way.
fn steps_from(near: &[Vec<usize>], start: usize) -> Vec<f64> {
    let mut steps = vec![usize::MAX; near.len()];
    steps[start] = 0;
    let mut order = vec![start];
    let mut i = 0;
    while let Some(&v) = order.get(i) {
        for &w in &near[v] {
            if steps[w] == usize::MAX {
                steps[w] = steps[v] + 1;
                order.push(w);
            }
        }
        i += 1;
    }
    let apart = order.last().map_or(0, |&v| steps[v]) + 1;
    steps.into_iter().map(|s| s.min(apart) as f64).collect()
}

/// Brandes and Pich's start for a layout: the main directions of the distances to a few vertices far from each other.
fn unfolded<const N: usize>(near: &[Vec<usize>], random: &mut Random, pause: &mut dyn FnMut(usize) -> Result<()>) -> Result<Vec<Point<N>>> {
    let n = near.len();
    let pivots = n.min(50);
    let mut columns: Vec<Vec<f64>> = Vec::with_capacity(pivots);
    let (mut closest, mut pivot) = (vec![f64::INFINITY; n], 0);
    for _ in 0..pivots {
        pause(n + near.iter().map(Vec::len).sum::<usize>())?;
        let steps = steps_from(near, pivot);
        closest.iter_mut().zip(&steps).for_each(|(c, s)| *c = c.min(*s));
        pivot = (0..n).fold(0, |best, v| if closest[v] > closest[best] { v } else { best });
        columns.push(steps.into_iter().map(|s| s * s).collect());
    }
    // Rows and columns with mean 0.
    for c in &mut columns {
        let mean = c.iter().sum::<f64>() / n as f64;
        c.iter_mut().for_each(|x| *x -= mean);
    }
    for v in 0..n {
        let mean = columns.iter().map(|c| c[v]).sum::<f64>() / pivots as f64;
        columns.iter_mut().for_each(|c| c[v] -= mean);
    }
    pause(n * pivots * pivots)?;
    let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f64>();
    let products: Vec<Vec<f64>> = columns.iter().map(|a| columns.iter().map(|b| dot(a, b)).collect()).collect();
    let mut places = vec![[0.0; N]; n];
    let mut axes: Vec<Vec<f64>> = Vec::new();
    for axis in 0..N.min(pivots) {
        // The main direction that is left, by repeated multiplication.
        let mut v: Vec<f64> = (0..pivots).map(|_| random.unit() - 0.5).collect();
        for _ in 0..200 {
            for a in &axes {
                let k = dot(a, &v);
                v.iter_mut().zip(a).for_each(|(v, a)| *v -= k * a);
            }
            let next: Vec<f64> = products.iter().map(|row| dot(row, &v)).collect();
            let size = dot(&next, &next).sqrt();
            if size <= 1e-9 * products[0][0].abs() {
                v.fill(0.0);
                break;
            }
            v = next.into_iter().map(|x| x / size).collect();
        }
        for (i, p) in places.iter_mut().enumerate() {
            p[axis] = columns.iter().zip(&v).map(|(c, v)| c[i] * v).sum();
        }
        axes.push(v);
    }
    Ok(places)
}

/// Moves the middle to the origin and makes the mean edge 1 long.
fn normalized<const N: usize>(places: &mut [Point<N>], edges: &[(usize, usize)]) {
    let mut middle = [0.0; N];
    places.iter().for_each(|p| add(&mut middle, p, 1.0 / places.len() as f64));
    let lengths: Vec<f64> = edges.iter().filter(|e| e.0 != e.1).map(|e| square(&minus(&places[e.0], &places[e.1])).sqrt()).collect();
    let mean = lengths.iter().sum::<f64>() / lengths.len().max(1) as f64;
    let scale = if mean > 0.0 { 1.0 / mean } else { 1.0 };
    for p in places {
        *p = std::array::from_fn(|i| (p[i] - middle[i]) * scale);
    }
}

/// Fruchterman and Reingold's springs along the edges and charges at the vertices, with Hu's choice of the steps.
fn layout<const N: usize>(vertices: usize, edges: &[(usize, usize)], pause: &mut dyn FnMut(usize) -> Result<()>) -> Result<Vec<Point<N>>> {
    if vertices < 2 {
        return Ok(vec![[0.0; N]; vertices]);
    }
    let mut near = vec![Vec::new(); vertices];
    let mut groups = Groups::new(vertices);
    let mut parts = vertices;
    for &(a, b) in edges.iter().filter(|e| e.0 != e.1) {
        near[a].push(b);
        near[b].push(a);
        parts -= usize::from(groups.join(a, b));
    }
    for list in &mut near {
        list.sort_unstable();
        list.dedup();
    }
    let mut random = Random::new(vertices as u64);
    let mut places = unfolded::<N>(&near, &mut random, pause)?;
    normalized(&mut places, edges);
    // Vertices that fell on one point part.
    places.iter_mut().flatten().for_each(|x| *x += 0.1 * (random.unit() - 0.5));
    // Without a way between them, parts would drift off for ever.
    let gravity = if parts > 1 { 0.1 } else { 0.0 };
    let (mut step, mut energy, mut gains) = (0.5, f64::INFINITY, 0);
    for _ in 0..500 {
        pause(vertices * 64 + edges.len())?;
        let cells = Cells::new(&places);
        let mut total = 0.0;
        let moves: Vec<Point<N>> = places
            .iter()
            .zip(&near)
            .map(|(p, near)| {
                let mut force = cells.push(p);
                add(&mut force, p, -gravity);
                for &w in near {
                    let d = minus(&places[w], p);
                    add(&mut force, &d, square(&d).sqrt());
                }
                let size = square(&force);
                total += size;
                // Near its place of rest a vertex takes shorter steps.
                let k = step / size.sqrt().max(step);
                force.map(|x| x * k)
            })
            .collect();
        places.iter_mut().zip(&moves).for_each(|(p, m)| add(p, m, 1.0));
        if total < energy {
            gains += 1;
            if gains >= 5 {
                (gains, step) = (0, step / 0.9);
            }
        } else {
            (gains, step) = (0, step * 0.9);
        }
        energy = total;
        if step < 4e-3 || total < 1e-8 * vertices as f64 {
            break;
        }
    }
    normalized(&mut places, edges);
    Ok(places)
}

/// Places in the plane for vertices `0..vertices`, the same each time: edges pull, vertices push, the mean edge is 1 long and
/// the middle is the origin.
pub fn spring_layout_2d(vertices: usize, edges: &[(usize, usize)]) -> Vec<[f64; 2]> {
    layout(vertices, edges, &mut |_| Ok(())).unwrap_or_default()
}

/// The same in space.
pub fn spring_layout_3d(vertices: usize, edges: &[(usize, usize)]) -> Vec<[f64; 3]> {
    layout(vertices, edges, &mut |_| Ok(())).unwrap_or_default()
}

fn embedding<const N: usize>(args: &[Expr], env: &mut Env) -> Outcome {
    on_graph(args, env, |g, _, env| {
        let places = layout::<N>(g.vertices.len(), &g.pairs(), &mut |n| work(env, n))?;
        Ok(Some(Expr::matrix(N, places.into_iter().flatten().collect())))
    })
}

// Families

/// `n` numbers of vertices, at least `least`.
fn size(e: &Expr, least: usize) -> Result<usize> {
    let n = count(e)?;
    if n < least { bad(format!("this graph has at least {least} vertices")) } else { Ok(n) }
}

/// Vertices numbered through the grid with the first direction fastest, with an edge to the next in every direction.
fn grid(dims: &[usize], env: &mut Env) -> Outcome {
    let n = dims.iter().fold(1u64, |n, d| n.saturating_mul(*d as u64));
    env.charge(n.saturating_mul(dims.len() as u64))?;
    let n = n as usize;
    let mut edges = Vec::new();
    for v in 0..n {
        let mut stride = 1;
        for d in dims {
            if v / stride % d + 1 < *d {
                edges.push((v, v + stride));
            }
            stride *= d;
        }
    }
    Graph::plain(n, edges, env).map(Some)
}

/// All edges between different groups of the given sizes.
fn complete(sizes: &[usize], env: &mut Env) -> Outcome {
    let group: Vec<usize> = {
        let n = sizes.iter().fold(0u64, |n, s| n.saturating_add(*s as u64));
        env.charge(n.saturating_mul(n) / 2)?;
        sizes.iter().enumerate().flat_map(|(i, s)| std::iter::repeat_n(i, *s)).collect()
    };
    let n = group.len();
    let edges = (0..n).flat_map(|a| (a + 1..n).map(move |b| (a, b))).filter(|(a, b)| group[*a] != group[*b]).collect();
    Graph::plain(n, edges, env).map(Some)
}

fn petersen(n: usize, k: usize, env: &mut Env) -> Outcome {
    if n < 3 || k == 0 || 2 * k >= n {
        return bad("petersen_graph(n, k) has 0 < k < n/2");
    }
    env.charge(3 * n as u64)?;
    let outer = (0..n).map(|i| (i, (i + 1) % n));
    let spokes = (0..n).map(|i| (i, n + i));
    let inner = (0..n).map(|i| (n + i, n + (i + k) % n));
    Graph::plain(2 * n, outer.chain(spokes).chain(inner).collect(), env).map(Some)
}

/// `m` different pairs of `n` vertices, each set as likely (Floyd's method).
fn random_graph(n: usize, m: usize, env: &mut Env) -> Outcome {
    let all = n as u64 * (n as u64 - 1) / 2;
    if m as u64 > all {
        return bad(format!("{n} vertices have only {all} pairs"));
    }
    env.charge(m as u64)?;
    let chosen = with_random(env, |_, random| {
        let mut chosen = HashSet::new();
        for i in all - m as u64..all {
            let x = random.below(i + 1);
            if !chosen.insert(x) {
                chosen.insert(i);
            }
        }
        Ok(chosen)
    })?;
    let mut chosen: Vec<u64> = chosen.into_iter().collect();
    chosen.sort_unstable();
    // Pair x counts through (0, 1), (0, 2), (1, 2), (0, 3), ...
    let pair = |x: u64| {
        let mut b = ((2.0 * x as f64 + 0.25).sqrt() + 0.5) as u64;
        while b * (b - 1) / 2 > x {
            b -= 1;
        }
        while b * (b + 1) / 2 <= x {
            b += 1;
        }
        ((x - b * (b - 1) / 2) as usize, b as usize)
    };
    Graph::plain(n, chosen.into_iter().map(pair).collect(), env).map(Some)
}

/// Barabasi and Albert's growth: each new vertex joins `k` others, more likely those with many edges.
fn scale_free(n: usize, k: usize, env: &mut Env) -> Outcome {
    if n <= k {
        return bad("barabasi_albert_graph(n, k) has more than k vertices");
    }
    env.charge((n as u64).saturating_mul(k as u64))?;
    let edges = with_random(env, |_, random| {
        let mut edges: Vec<(usize, usize)> = (0..=k).flat_map(|a| (a + 1..=k).map(move |b| (a, b))).collect();
        for v in k + 1..n {
            // An end of a random edge is a vertex with a chance by its degree.
            let (old, mut chosen) = (edges.len() as u64, Vec::with_capacity(k));
            while chosen.len() < k {
                let (a, b) = edges[random.below(old) as usize];
                let w = if random.below(2) == 0 { a } else { b };
                if !chosen.contains(&w) {
                    chosen.push(w);
                }
            }
            chosen.sort_unstable();
            edges.extend(chosen.into_iter().map(|w| (w, v)));
        }
        Ok(edges)
    })?;
    Graph::plain(n, edges, env).map(Some)
}

// Functions

/// Runs `f` with the graph in the first argument and the arguments after it.
fn on_graph(args: &[Expr], env: &mut Env, f: impl FnOnce(Graph, &[Expr], &mut Env) -> Outcome) -> Outcome {
    let Some((g, rest)) = args.split_first() else { return Ok(None) };
    match Graph::read(g, env)? {
        Some(g) => f(g, rest, env),
        None => Ok(None),
    }
}

/// An integer matrix filled by `f`, row after row.
fn matrix(rows: usize, columns: usize, env: &mut Env, f: impl FnOnce(&mut [i64])) -> Outcome {
    if rows == 0 || columns == 0 {
        return Ok(Some(Expr::list(vec![Expr::list([]); rows])));
    }
    let size = (rows as u64).saturating_mul(columns as u64);
    env.charge(size / 8 + 1)?;
    let mut data = vec![0; size as usize];
    f(&mut data);
    Ok(Some(Expr::PackedI64([rows, columns].into(), data.into())))
}

fn adjacency(g: &Graph, a: &mut [i64], k: i64) {
    let n = g.vertices.len();
    for e in &g.edges {
        a[e.from * n + e.to] += k;
        if !e.directed && e.from != e.to {
            a[e.to * n + e.from] += k;
        }
    }
}

/// How many edges leave and enter each vertex; one without a direction does both.
fn degrees(g: &Graph) -> (Vec<i64>, Vec<i64>) {
    let n = g.vertices.len();
    let (mut out, mut into) = (vec![0; n], vec![0; n]);
    for e in &g.edges {
        out[e.from] += 1;
        into[e.to] += 1;
        if !e.directed {
            out[e.to] += 1;
            into[e.from] += 1;
        }
    }
    (out, into)
}

/// A number for each vertex, or that of the one asked for.
fn for_vertices(g: &Graph, rest: &[Expr], values: Vec<i64>) -> Outcome {
    match rest {
        [] => Ok(Some(Expr::PackedI64([values.len()].into(), values.into()))),
        [v] => Ok(Some(Expr::int(values[g.index(v)?]))),
        _ => Ok(None),
    }
}

fn laplacian(args: &[Expr], env: &mut Env) -> Outcome {
    on_graph(args, env, |g, _, env| {
        let n = g.vertices.len();
        matrix(n, n, env, |a| {
            adjacency(&g, a, -1);
            // Every row adds up to 0.
            for (i, row) in a.chunks_exact_mut(n).enumerate() {
                row[i] -= row.iter().sum::<i64>();
            }
        })
    })
}

fn register(r: &mut Registry) {
    r.function("Graph", "graph([[1, 2], [2, 3]]), graph([undirected_edge(a, b), ...]), graph(vertices, edges, {edge_weight: [...]})", |env, args| {
        let g = Graph::from_args(args)?;
        if let Some(g) = &g {
            env.charge((g.vertices.len() + g.edges.len()) as u64)?;
        }
        Ok(g.map(Graph::into_expr))
    });
    r.function("DirectedEdge", "directed_edge(a, b): an edge from a to b, also written [a, b]", |_, _| Ok(None));
    r.function("UndirectedEdge", "undirected_edge(a, b): an edge between a and b", |_, _| Ok(None));
    families(r);
    parts(r);
    paths(r);
    r.function("GraphEmbedding", "graph_embedding(g): a place in the plane for each vertex", |env, args| embedding::<2>(args, env));
    r.function("GraphEmbedding3D", "graph_embedding_3d(g): a place in space for each vertex", |env, args| embedding::<3>(args, env));
}

fn families(r: &mut Registry) {
    r.function("CompleteGraph", "complete_graph(n): an edge between any two; complete_graph([m, n]): between any two of different groups", |env, args| match args {
        [n] => match n.items() {
            Some(sizes) => complete(&sizes.iter().map(count).collect::<Result<Vec<_>>>()?, env),
            None => complete(&vec![1; size(n, 1)?], env),
        },
        _ => Ok(None),
    });
    r.function("CycleGraph", "cycle_graph(n): a ring", |env, args| {
        let [n] = args else { return Ok(None) };
        let n = size(n, 3)?;
        env.charge(n as u64)?;
        Graph::plain(n, (0..n).map(|i| (i, (i + 1) % n)).collect(), env).map(Some)
    });
    r.function("PathGraph", "path_graph(n), path_graph([a, b, ...]): one after the other", |env, args| {
        let [n] = args else { return Ok(None) };
        if let Some(vertices) = n.items() {
            let edges: Vec<Expr> = vertices.windows(2).map(|w| Expr::call("UndirectedEdge", [w[0].clone(), w[1].clone()])).collect();
            return Graph::build(vertices.into_owned(), &edges, None).map(|g| Some(g.into_expr()));
        }
        let n = count(n)?;
        env.charge(n as u64)?;
        Graph::plain(n, (1..n).map(|i| (i - 1, i)).collect(), env).map(Some)
    });
    r.function("StarGraph", "star_graph(n): vertex 1 with an edge to each other", |env, args| {
        let [n] = args else { return Ok(None) };
        let n = count(n)?;
        env.charge(n as u64)?;
        Graph::plain(n, (1..n).map(|i| (0, i)).collect(), env).map(Some)
    });
    r.function("GridGraph", "grid_graph([m, n]), grid_graph([m, n, k]): a grid of any number of directions", |env, args| match args {
        [dims] => match dims.items() {
            Some(dims) => grid(&dims.iter().map(count).collect::<Result<Vec<_>>>()?, env),
            None => Ok(None),
        },
        _ => Ok(None),
    });
    r.function("HypercubeGraph", "hypercube_graph(d): the corners and edges of a cube with d directions", |env, args| {
        let [d] = args else { return Ok(None) };
        grid(&vec![2; count(d)?.min(64)], env)
    });
    r.function("PetersenGraph", "petersen_graph(), petersen_graph(n, k): a ring of n, and one inside with steps of k", |env, args| match args {
        [] => petersen(5, 2, env),
        [n, k] => petersen(count(n)?, count(k)?, env),
        _ => Ok(None),
    });
    r.function("RandomGraph", "random_graph([n, m]): n vertices with m edges between random pairs", |env, args| {
        let Some([n, m]) = args.first().and_then(|a| a.items()).and_then(|a| <[Expr; 2]>::try_from(a.into_owned()).ok()) else { return Ok(None) };
        random_graph(count(&n)?, if m.is_zero() { 0 } else { count(&m)? }, env)
    });
    r.function("BarabasiAlbertGraph", "barabasi_albert_graph(n, k): grown by vertices that join k others, rather those with many edges", |env, args| {
        let [n, k] = args else { return Ok(None) };
        scale_free(count(n)?, count(k)?, env)
    });
}

fn parts(r: &mut Registry) {
    r.function("VertexList", "vertex_list(g)", |env, args| on_graph(args, env, |g, _, _| Ok(Some(Expr::list(g.vertices)))));
    r.function("EdgeList", "edge_list(g)", |env, args| on_graph(args, env, |g, _, _| Ok(Some(g.edge_list()))));
    r.function("VertexCount", "vertex_count(g)", |env, args| on_graph(args, env, |g, _, _| Ok(Some(Expr::int(g.vertices.len() as i64)))));
    r.function("EdgeCount", "edge_count(g)", |env, args| on_graph(args, env, |g, _, _| Ok(Some(Expr::int(g.edges.len() as i64)))));
    r.function("AdjacencyMatrix", "adjacency_matrix(g): how many edges lead from vertex i to vertex j", |env, args| {
        on_graph(args, env, |g, _, env| matrix(g.vertices.len(), g.vertices.len(), env, |a| adjacency(&g, a, 1)))
    });
    r.function("IncidenceMatrix", "incidence_matrix(g): a row for each vertex, a column for each edge; -1 where an edge with a direction starts", |env, args| {
        on_graph(args, env, |g, _, env| {
            let m = g.edges.len();
            matrix(g.vertices.len(), m, env, |a| {
                for (i, e) in g.edges.iter().enumerate() {
                    a[e.from * m + i] += if e.directed { -1 } else { 1 };
                    a[e.to * m + i] += 1;
                }
            })
        })
    });
    r.function("GraphLaplacian", "graph_laplacian(g): the degrees on the diagonal less the adjacency matrix", |env, args| laplacian(args, env));
    r.function("KirchhoffMatrix", "kirchhoff_matrix(g): the same as graph_laplacian(g)", |env, args| laplacian(args, env));
    r.function("VertexDegree", "vertex_degree(g), vertex_degree(g, v): how many edges a vertex has", |env, args| {
        on_graph(args, env, |g, rest, _| {
            let mut all = vec![0; g.vertices.len()];
            g.edges.iter().for_each(|e| {
                all[e.from] += 1;
                all[e.to] += 1;
            });
            for_vertices(&g, rest, all)
        })
    });
    r.function("VertexOutDegree", "vertex_out_degree(g), vertex_out_degree(g, v): how many edges leave a vertex", |env, args| on_graph(args, env, |g, rest, _| for_vertices(&g, rest, degrees(&g).0)));
    r.function("VertexInDegree", "vertex_in_degree(g), vertex_in_degree(g, v): how many edges enter a vertex", |env, args| on_graph(args, env, |g, rest, _| for_vertices(&g, rest, degrees(&g).1)));
}

fn paths(r: &mut Registry) {
    r.function("ConnectedComponents", "connected_components(g): the sets of vertices with ways between them both to and fro, the largest first", |env, args| {
        on_graph(args, env, |g, _, _| Ok(Some(Expr::list(strong_components(&g.ways()).iter().map(|c| g.named(c)).collect::<Vec<_>>()))))
    });
    r.function("WeaklyConnectedComponents", "weakly_connected_components(g): the sets that hang together whatever the directions", |env, args| {
        on_graph(args, env, |g, _, _| {
            let mut groups = Groups::new(g.vertices.len());
            g.edges.iter().for_each(|e| {
                groups.join(e.from, e.to);
            });
            let group: Vec<usize> = (0..g.vertices.len()).map(|v| groups.of(v)).collect();
            Ok(Some(Expr::list(by_size(&group).iter().map(|c| g.named(c)).collect::<Vec<_>>())))
        })
    });
    r.function("FindShortestPath", "find_shortest_path(g, a, b): the vertices on a shortest way; [] without one", |env, args| {
        on_graph(args, env, |g, rest, env| {
            let [a, b] = rest else { return Ok(None) };
            let (a, b, lengths) = (g.index(a)?, g.index(b)?, g.lengths()?);
            let path = reach(&g.shortest_ways(&lengths), &lengths, a, env)?.path(b);
            Ok(Some(path.map_or_else(|| Expr::list([]), |p| g.named(&p.0))))
        })
    });
    r.function("GraphDistance", "graph_distance(g, a, b), graph_distance(g, a): the length of a shortest way", |env, args| {
        on_graph(args, env, |g, rest, env| {
            let (a, b) = match rest {
                [a] => (a, None),
                [a, b] => (a, Some(g.index(b)?)),
                _ => return Ok(None),
            };
            let lengths = g.lengths()?;
            let found = reach(&g.shortest_ways(&lengths), &lengths, g.index(a)?, env)?;
            match b {
                Some(b) => path_length(&g, found.path(b)).map(Some),
                None => (0..g.vertices.len()).map(|b| path_length(&g, found.path(b))).collect::<Result<Vec<_>>>().map(|d| Some(crate::expr::collections::pack(d))),
            }
        })
    });
    r.function("FindSpanningTree", "find_spanning_tree(g): the edges of least weight that hold the graph together", |env, args| {
        on_graph(args, env, |g, _, _| spanning_tree(g).map(|t| Some(t.into_expr())))
    });
    r.function("TopologicalSort", "topological_sort(g): every vertex before those it leads to", |env, args| {
        on_graph(args, env, |g, _, env| {
            let found = topological(&g).map(|order| g.named(&order)).ok_or_else(|| MathsError::NoAnswer("the graph goes in circles".into()));
            or_unevaluated(env, found)
        })
    });
    r.function("PageRankCentrality", "page_rank_centrality(g), page_rank_centrality(g, damping): the share of a random walk at each vertex", |env, args| {
        on_graph(args, env, |g, rest, env| {
            let damping = rest.first().map_or(Some(0.85), to_real).filter(|d| (0.0..1.0).contains(d));
            let Some(damping) = damping else { return bad("the damping is from 0 up to 1, without 1") };
            if g.vertices.is_empty() {
                return Ok(Some(Expr::list([])));
            }
            page_rank(&g, damping, env).map(|v| Some(Expr::vector(v)))
        })
    });
    r.function("BetweennessCentrality", "betweenness_centrality(g): how many shortest ways between others pass each vertex", |env, args| {
        on_graph(args, env, |g, _, env| betweenness(&g, env).map(|v| Some(Expr::vector(v))))
    });
    r.function("ClusteringCoefficient", "clustering_coefficient(g), clustering_coefficient(g, v): how often two neighbours are neighbours", |env, args| {
        on_graph(args, env, |g, rest, env| {
            let pairs = closed_pairs(&g, env)?;
            let (closed, all) = match rest {
                [] => pairs.iter().fold((0, 0), |s, p| (s.0 + p.0, s.1 + p.1)),
                [v] => pairs[g.index(v)?],
                _ => return Ok(None),
            };
            Ok(Some(if all == 0 { Expr::zero() } else { Expr::ratio(closed, all) }))
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The least distance of two vertices, when the mean edge is 1.
    fn least_gap<const N: usize>(places: &[[f64; N]]) -> f64 {
        let mut least = f64::INFINITY;
        for (i, a) in places.iter().enumerate() {
            places[..i].iter().for_each(|b| least = least.min(square(&minus(a, b)).sqrt()));
        }
        least
    }

    #[test]
    fn a_grid_unfolds_flat() {
        let side = 12;
        let edges: Vec<(usize, usize)> = (0..side * side).flat_map(|v| [(v % side + 1 < side).then_some((v, v + 1)), (v + side < side * side).then_some((v, v + side))]).flatten().collect();
        let places = spring_layout_2d(side * side, &edges);
        assert_eq!(places, spring_layout_2d(side * side, &edges));
        assert!(least_gap(&places) > 0.4, "{}", least_gap(&places));
        // Every square keeps the sense in which its corners go round.
        let turn = |a: usize, b: usize, c: usize| {
            let (p, q) = (minus(&places[b], &places[a]), minus(&places[c], &places[a]));
            p[0] * q[1] - p[1] * q[0]
        };
        let signs: Vec<bool> = (0..side * (side - 1)).filter(|v| v % side + 1 < side).map(|v| turn(v, v + 1, v + side) > 0.0).collect();
        assert!(signs.iter().all(|s| *s == signs[0]));
        let space = spring_layout_3d(side * side, &edges);
        assert!(least_gap(&space) > 0.4);
    }

    #[test]
    fn the_cells_push_as_the_points_do() {
        let mut random = Random::new(5);
        let points: Vec<[f64; 3]> = (0..400).map(|_| std::array::from_fn(|_| random.unit() * 9.0 - 4.0)).collect();
        let cells = Cells::new(&points);
        for p in points.iter().step_by(37) {
            let mut force = [0.0; 3];
            for q in points.iter().filter(|q| *q != p) {
                let d = minus(p, q);
                add(&mut force, &d, 1.0 / square(&d));
            }
            assert!(square(&minus(&cells.push(p), &force)).sqrt() < 0.05 * (1.0 + square(&force).sqrt()));
        }
    }
}
