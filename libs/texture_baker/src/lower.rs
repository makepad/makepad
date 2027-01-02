//! Lowers a recipe graph to the data the bake shaders run.
//!
//! One fused shader executes every pointwise chain: a pass is a list of
//! instructions in a data texture, run over sixteen vec4 registers. A graph of
//! any shape therefore needs no shader of its own. A node gets a tile of its
//! own only where a filter reads it away from the current texel (the inputs of
//! warp, blur and slope blur), where a blur writes it, or where a pass would
//! outgrow its registers, instructions or textures.

use makepad_math::deterministic as gm;
use makepad_texture_recipe::{noise::rnd, Blend, Cells, Channel, Node, Noise, Program};
use std::collections::BTreeSet;

pub(crate) const REGISTERS: usize = 16;
pub(crate) const INSTRUCTIONS: usize = 64;
pub(crate) const SOURCES: usize = 6;
/// Texels of an instruction: (op, destination, a, b) and three of operands.
const STRIDE: usize = 4;
/// Samples a blur pass sums at each stride.
pub(crate) const BLUR_RADIX: usize = 16;
pub(crate) const DATA_WIDTH: usize = 1024;
const DATA_HEIGHT_MAX: usize = 8192;
/// Lattice counts stay exact in the shader's f32 arithmetic up to here.
const COUNT_MAX: u32 = 1 << 22;

mod op {
    pub const LOAD: f32 = 0.0;
    pub const CONST: f32 = 1.0;
    pub const SELECT: f32 = 2.0;
    pub const BLEND: f32 = 3.0;
    pub const LEVELS: f32 = 4.0;
    pub const INVERT: f32 = 5.0;
    pub const THRESHOLD: f32 = 6.0;
    pub const COLORIZE: f32 = 7.0;
    pub const MIX: f32 = 8.0;
    pub const PACK: f32 = 9.0;
    pub const LINEAR: f32 = 10.0;
    pub const VALUE: f32 = 11.0;
    pub const GRADIENT_NOISE: f32 = 12.0;
    pub const WORLEY: f32 = 13.0;
    pub const CELLS: f32 = 14.0;
    pub const GRADIENT: f32 = 15.0;
    pub const SPECKLE: f32 = 16.0;
    pub const STROKES: f32 = 17.0;
    pub const CRACKS: f32 = 18.0;
    pub const WARP: f32 = 19.0;
    pub const SLOPE: f32 = 20.0;
}

/// A float target of the bake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Tile(pub usize);

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Step {
    /// The fused shader over `count` instructions from data texel `first`.
    Run { first: usize, count: usize, sources: Vec<Tile>, to: Tile },
    /// One digit of a running box sum along an axis.
    Blur { from: Tile, to: Tile, vertical: bool, digit: BlurDigit },
}

/// A box of `W` samples summed in base [`BLUR_RADIX`]: x holds the sum of
/// `stride` samples from each texel on, y the samples of the box added so far.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BlurDigit {
    pub stride: f32,
    pub digit: f32,
    pub covered: f32,
    pub first: bool,
    /// The last digit centres the box on the texel and divides by its size.
    pub finish: Option<(f32, f32)>,
}

#[derive(Debug)]
pub(crate) struct Plan {
    pub steps: Vec<Step>,
    pub tiles: usize,
    pub data: Vec<f32>,
    /// x: height, y: roughness.
    pub fields: Tile,
    /// Linear colour, and the alpha asked for in w.
    pub base: Tile,
    pub normal_strength: f32,
}

struct Lowering<'a> {
    program: &'a Program,
    /// The field that goes with the colour.
    alpha: Option<usize>,
    n: usize,
    live: Vec<bool>,
    tiles: Vec<Option<Tile>>,
    next: usize,
    data: Vec<[f32; 4]>,
    steps: Vec<Step>,
    /// Data already laid out for a node: a ramp or a stroke grid.
    laid: Vec<Option<usize>>,
}

/// What a pass writes: one node, or a map packed from several.
#[derive(Clone, Copy)]
enum Goal { Node(usize), Fields, Base }

/// A pass that does not fit; the node to give a tile first.
struct Split(usize);

pub(crate) fn lower(program: &Program, n: usize, alpha: Option<usize>) -> Result<Plan, String> {
    let outputs = program.validate()?;
    if !n.is_power_of_two() || n < 4 { return Err(format!("bake: size {n}: expected a power of two from 4")); }
    let nodes = &program.nodes;
    let mut live = vec![false; nodes.len()];
    for i in outputs.nodes().chain(alpha) { live[i] = true; }
    for i in (0..nodes.len()).rev() { if live[i] { for input in nodes[i].inputs() { live[input] = true; } } }
    let mut kept = BTreeSet::new();
    for (i, node) in nodes.iter().enumerate().filter(|(i, _)| live[*i]) {
        if let Node::Warp { a, by, .. } | Node::SlopeBlur { a, by, .. } = node { kept.extend([*a, *by]); }
        if let Node::Blur { a, .. } = node { kept.extend([*a, i]); }
    }
    // Every retry keeps one node more, so this ends.
    loop {
        let mut l = Lowering { program, alpha, n, live: live.clone(), tiles: vec![None; nodes.len()], next: 0, data: Vec::new(), steps: Vec::new(), laid: vec![None; nodes.len()] };
        match l.passes(&kept)? {
            Ok((fields, base)) => {
                let height = l.data.len().div_ceil(DATA_WIDTH).next_power_of_two();
                if height > DATA_HEIGHT_MAX { return Err(format!("bake: {} texels of recipe data do not fit a {DATA_WIDTH}x{DATA_HEIGHT_MAX} texture", l.data.len())); }
                l.data.resize(DATA_WIDTH * height, [0.0; 4]);
                return Ok(Plan { steps: l.steps, tiles: l.next, data: l.data.into_flattened(), fields, base, normal_strength: outputs.normal_strength });
            }
            Err(Split(node)) => assert!(kept.insert(node), "a kept node is never split again"),
        }
    }
}

impl Lowering<'_> {
    fn tile(&mut self) -> Tile { self.next += 1; Tile(self.next - 1) }

    fn passes(&mut self, kept: &BTreeSet<usize>) -> Result<Result<(Tile, Tile), Split>, String> {
        for &i in kept {
            let to = if let Node::Blur { a, radius } = self.program.nodes[i] {
                self.blur(self.tiles[a].expect("a blur's input is kept"), radius)
            } else {
                match self.pass(Goal::Node(i))? { Ok(tile) => tile, Err(split) => return Ok(Err(split)) }
            };
            self.tiles[i] = Some(to);
        }
        let fields = match self.pass(Goal::Fields)? { Ok(tile) => tile, Err(split) => return Ok(Err(split)) };
        let base = match self.pass(Goal::Base)? { Ok(tile) => tile, Err(split) => return Ok(Err(split)) };
        Ok(Ok((fields, base)))
    }

    fn blur(&mut self, from: Tile, radius: f32) -> Tile {
        let r = (radius * self.n as f32).round() as usize;
        if r == 0 { return from; }
        let width = 2 * r + 1;
        let mut at = from;
        for vertical in [false, true] {
            let (mut stride, mut rest, mut covered) = (1, width, 0);
            while rest > 0 {
                let digit = rest % BLUR_RADIX;
                rest /= BLUR_RADIX;
                let to = self.tile();
                self.steps.push(Step::Blur { from: at, to, vertical, digit: BlurDigit {
                    stride: stride as f32, digit: digit as f32, covered: covered as f32, first: stride == 1,
                    finish: (rest == 0).then(|| (r as f32, 1.0 / width as f32)),
                } });
                covered += digit * stride;
                stride *= BLUR_RADIX;
                at = to;
            }
        }
        at
    }

    /// The nodes a pass computes, in recorded order: from its roots back to
    /// the nodes that already have a tile.
    fn needed(&self, roots: &[usize]) -> Vec<usize> {
        let mut needed = BTreeSet::new();
        let mut open = roots.to_vec();
        while let Some(i) = open.pop() {
            if !needed.insert(i) || self.tiles[i].is_some() { continue; }
            // A filter samples its inputs' tiles itself.
            if !matches!(self.program.nodes[i], Node::Warp { .. } | Node::SlopeBlur { .. }) { open.extend(self.program.nodes[i].inputs()); }
        }
        needed.into_iter().collect()
    }

    fn pass(&mut self, goal: Goal) -> Result<Result<Tile, Split>, String> {
        let out = self.program.outputs.as_ref().expect("validated");
        let roots = match goal {
            Goal::Node(i) => vec![i],
            Goal::Fields => vec![out.height, out.roughness],
            Goal::Base => std::iter::once(out.base_color).chain(self.alpha).collect(),
        };
        let needed = self.needed(&roots);
        let mark = self.data.len();
        let laid = self.laid.clone();
        // Side tables come before the code that names them.
        for &i in &needed { if self.tiles[i].is_none() { self.lay_out(i)?; } }
        let Some((code, sources)) = self.emit(goal, &roots, &needed)? else {
            self.data.truncate(mark);
            self.laid = laid;
            return Ok(Err(Split(self.middle(&roots, &needed))));
        };
        let first = self.data.len();
        self.data.extend(code.iter().flatten());
        let to = self.tile();
        self.steps.push(Step::Run { first, count: code.len(), sources, to });
        Ok(Ok(to))
    }

    /// The computed node whose own share of the pass is nearest to half.
    fn middle(&self, roots: &[usize], needed: &[usize]) -> usize {
        let computed = |i: &usize| self.tiles[*i].is_none();
        let whole = needed.iter().filter(|i| computed(i)).count();
        needed.iter().copied().filter(computed)
            .filter(|i| roots.len() > 1 || !roots.contains(i))
            .filter(|&i| !matches!(self.program.nodes[i], Node::Const(_) | Node::Color(_)))
            .min_by_key(|&i| (2 * self.needed(&[i]).iter().filter(|i| computed(i)).count()).abs_diff(whole))
            .expect("a pass over its limits computes more than its root")
    }

    /// The instructions of a pass and the tiles it samples, or `None` when it
    /// is over a limit.
    fn emit(&self, goal: Goal, roots: &[usize], needed: &[usize]) -> Result<Option<(Vec<[[f32; 4]; STRIDE]>, Vec<Tile>)>, String> {
        let nodes = &self.program.nodes;
        let mut last_use: Vec<usize> = vec![0; nodes.len()];
        for &i in needed {
            if self.tiles[i].is_none() && !matches!(nodes[i], Node::Warp { .. } | Node::SlopeBlur { .. }) { for input in nodes[i].inputs() { last_use[input] = last_use[input].max(i); } }
        }
        for &i in roots { last_use[i] = usize::MAX; }
        let mut code: Vec<[[f32; 4]; STRIDE]> = Vec::new();
        let mut sources: Vec<Tile> = Vec::new();
        let mut register = vec![usize::MAX; nodes.len()];
        // The last instruction that reads each register, by node.
        let mut busy = [None::<usize>; REGISTERS];
        // Cells already computed in this pass, their register and end.
        let mut cells: Vec<(usize, usize)> = Vec::new();
        for &i in needed {
            let node = &nodes[i];
            let mut source = |tile: Tile| sources.iter().position(|t| *t == tile).unwrap_or_else(|| { sources.push(tile); sources.len() - 1 }) as f32;
            let reads = |j: usize| register[j] as f32;
            let mut select = None;
            // A register is free once its last reader has run; a reader may
            // write over an operand, so free before choosing.
            for slot in &mut busy { if slot.is_some_and(|end| end <= i) { *slot = None; } }
            let free = |busy: &[Option<usize>; REGISTERS]| busy.iter().position(Option::is_none);
            let words: [[f32; 4]; STRIDE] = if let Some(tile) = self.tiles[i] {
                [[op::LOAD, 0.0, source(tile), 0.0], [0.0; 4], [0.0; 4], [0.0; 4]]
            } else {
                let z = [0.0; 4];
                match node {
                    Node::Const(v) => [[op::CONST, 0.0, 0.0, 0.0], [*v; 4], z, z],
                    Node::Color(c) => [[op::CONST, 0.0, 0.0, 0.0], [c[0], c[1], c[2], 0.0], z, z],
                    Node::Noise { kind, scale, octaves, seed } => {
                        let p = (*scale).min((self.n / 2) as u32);
                        let (hi, lo) = halves(*seed);
                        match kind {
                            Noise::Value => [[op::VALUE, 0.0, 0.0, 0.0], [p as f32, hi, lo, 0.0], z, z],
                            Noise::Worley => [[op::WORLEY, 0.0, 0.0, 0.0], [p as f32, hi, lo, 0.0], z, z],
                            Noise::Perlin => [[op::GRADIENT_NOISE, 0.0, 0.0, 0.0], [p as f32, hi, lo, 1.0], [0.5, 0.0, 0.0, 0.0], z],
                            Noise::Fbm => {
                                // Octaves stop at the tile's Nyquist frequency, as in the CPU evaluator.
                                let (mut freq, mut count) = (p as usize, 1);
                                while count < *octaves && freq <= self.n / 4 { freq *= 2; count += 1; }
                                [[op::GRADIENT_NOISE, 0.0, 0.0, 0.0], [p as f32, hi, lo, count as f32], [0.85, 0.0, 0.0, 0.0], z]
                            }
                        }
                    }
                    Node::Cells { kind, count, gap, bevel, jitter, seed, channel } => {
                        if count.iter().any(|c| *c > COUNT_MAX) { return Err(format!("bake: cells: count {count:?} is over {COUNT_MAX}")); }
                        let mask = match channel { Channel::Height => [1.0, 0.0, 0.0, 0.0], Channel::Id => [0.0, 1.0, 0.0, 0.0], Channel::Edge => [0.0, 0.0, 1.0, 0.0] };
                        // The channels of one set of cells share its geometry.
                        let group: Vec<usize> = needed.iter().copied().filter(|&j| self.tiles[j].is_none() && same_cells(node, &nodes[j])).collect();
                        if group[0] != i {
                            let (_, r) = *cells.iter().find(|(first, _)| *first == group[0]).expect("the group's first node ran");
                            [[op::SELECT, 0.0, r as f32, 0.0], mask, z, z]
                        } else {
                            let border = group.iter().any(|&j| !matches!(nodes[j], Node::Cells { channel: Channel::Id, .. }));
                            let kind = match kind { Cells::Tiles => 0.0, Cells::Bricks => 1.0, Cells::Planks => 2.0, Cells::Voronoi => 3.0, Cells::Hex => 4.0 };
                            let (hi, lo) = halves(*seed);
                            select = Some((mask, *group.last().unwrap()));
                            [[op::CELLS, 0.0, 0.0, 0.0], [kind, count[0] as f32, count[1] as f32, *jitter], [hi, lo, *gap, *bevel], [f32::from(border), 0.0, 0.0, 0.0]]
                        }
                    }
                    Node::Gradient(dir) => {
                        let norm = dir[0].abs().max(dir[1].abs());
                        [[op::GRADIENT, 0.0, 0.0, 0.0], [dir[0] / norm, dir[1] / norm, 0.0, 0.0], z, z]
                    }
                    Node::Speckle { density, size, seed } => {
                        let p = (1.0 / size).ceil().min(self.n as f32).max(1.0).floor();
                        let radius = size * p * 0.4;
                        let (hi, lo) = halves(*seed);
                        [[op::SPECKLE, 0.0, 0.0, 0.0], [p, *density, radius * 0.5, radius + p / self.n as f32 * 0.5], [hi, lo, 0.0, 0.0], z]
                    }
                    Node::Scratches { .. } | Node::Drips { .. } => {
                        let drips = f32::from(matches!(node, Node::Drips { .. }));
                        [[op::STROKES, 0.0, 0.0, 0.0], [self.laid[i].expect("laid out") as f32, stroke_grid(self.n) as f32, drips, 0.0], z, z]
                    }
                    Node::Cracks { scale, width, seed } => {
                        let p = (*scale).min(self.n as u32) as f32;
                        let (hi, lo) = halves(*seed);
                        [[op::CRACKS, 0.0, 0.0, 0.0], [p, hi, lo, *width + p / self.n as f32 * 0.5], z, z]
                    }
                    Node::Blend { a, b, mode, amount, mask } => {
                        let mode = match mode { Blend::Mix => 0.0, Blend::Add => 1.0, Blend::Multiply => 2.0, Blend::Max => 3.0, Blend::Min => 4.0, Blend::Overlay => 5.0, Blend::Height => 6.0 };
                        [[op::BLEND, 0.0, reads(*a), reads(*b)], [mask.map_or(-1.0, reads), mode, *amount, 0.0], z, z]
                    }
                    Node::Levels { a, lo, hi, gamma } => [[op::LEVELS, 0.0, reads(*a), 0.0], [*lo, *hi, 1.0 / gamma, 0.0], z, z],
                    Node::Invert(a) => [[op::INVERT, 0.0, reads(*a), 0.0], z, z, z],
                    Node::Threshold { a, at, soft } => [[op::THRESHOLD, 0.0, reads(*a), 0.0], [at - soft * 0.5, at + soft * 0.5, 0.0, 0.0], z, z],
                    Node::Warp { a, by, amount } | Node::SlopeBlur { a, by, amount } => {
                        let op = if matches!(node, Node::Warp { .. }) { op::WARP } else { op::SLOPE };
                        [[op, 0.0, source(self.tiles[*a].expect("kept")), source(self.tiles[*by].expect("kept"))], [*amount, 0.0, 0.0, 0.0], z, z]
                    }
                    Node::Blur { .. } => unreachable!("a blur always has a tile"),
                    Node::Colorize { a, ramp } => [[op::COLORIZE, 0.0, reads(*a), 0.0], [self.laid[i].expect("laid out") as f32, ramp.len() as f32, 0.0, 0.0], z, z],
                    Node::MixColor { a, b, mask } => [[op::MIX, 0.0, reads(*a), reads(*b)], [reads(*mask), 0.0, 0.0, 0.0], z, z],
                }
            };
            let mut push = |mut words: [[f32; 4]; STRIDE], r: usize| { words[0][1] = r as f32; code.push(words); };
            if let Some((mask, end)) = select {
                let Some(r) = free(&busy) else { return Ok(None) };
                // Held until the group's last channel has been picked out.
                busy[r] = Some(end.max(i + 1));
                cells.push((i, r));
                push(words, r);
                let Some(channel) = free(&busy) else { return Ok(None) };
                busy[channel] = Some(last_use[i]);
                register[i] = channel;
                push([[op::SELECT, 0.0, r as f32, 0.0], mask, [0.0; 4], [0.0; 4]], channel);
            } else {
                let Some(r) = free(&busy) else { return Ok(None) };
                busy[r] = Some(last_use[i]);
                register[i] = r;
                push(words, r);
            }
        }
        // The shader writes out register 0.
        let out = self.program.outputs.as_ref().expect("validated");
        let r = |i: usize| register[i] as f32;
        code.push(match goal {
            Goal::Node(i) => [[op::SELECT, 0.0, r(i), 1.0], [0.0; 4], [0.0; 4], [0.0; 4]],
            Goal::Fields => [[op::PACK, 0.0, r(out.height), r(out.roughness)], [0.0; 4], [0.0; 4], [0.0; 4]],
            Goal::Base => [[op::LINEAR, 0.0, r(out.base_color), self.alpha.map_or(-1.0, r)], [0.0; 4], [0.0; 4], [0.0; 4]],
        });
        Ok((code.len() <= INSTRUCTIONS && sources.len() <= SOURCES).then_some((code, sources)))
    }

    /// Writes a node's side table, once however many passes read it.
    fn lay_out(&mut self, i: usize) -> Result<(), String> {
        if self.laid[i].is_some() || !self.live[i] { return Ok(()); }
        let first = self.data.len();
        match &self.program.nodes[i] {
            Node::Colorize { ramp, .. } => self.data.extend(ramp.iter().map(|(at, c)| [c[0], c[1], c[2], *at])),
            Node::Scratches { count, length, seed } => self.strokes(*count, *length, *seed, false)?,
            Node::Drips { count, length, seed } => self.strokes(*count, *length, *seed, true)?,
            _ => return Ok(()),
        }
        self.laid[i] = Some(first);
        Ok(())
    }

    /// The strokes near each cell of a grid over the tile: per cell the first
    /// entry and their number, per entry a stroke and the shift that brings
    /// the texel next to it across the tile's edge, per stroke two texels.
    fn strokes(&mut self, count: u32, length: f32, seed: u32, drips: bool) -> Result<(), String> {
        let n = self.n as f32;
        let grid = stroke_grid(self.n);
        let cell = n / grid as f32;
        let reach = (if drips { 0.004 } else { 0.0015 }) * n + 0.5 + 1.0;
        let room = DATA_WIDTH * DATA_HEIGHT_MAX;
        let mut strokes = Vec::new();
        let mut entries: Vec<Vec<[f32; 3]>> = vec![Vec::new(); grid * grid];
        let mut total = 0;
        for k in 0..count {
            let k = k as i32;
            let (x, y) = (rnd(k, 0, seed) * n, rnd(k, 1, seed) * n);
            let len = length * (0.4 + 0.6 * rnd(k, 2, seed)) * n;
            let angle = rnd(k, 3, seed) * std::f32::consts::TAU;
            let dir = if drips { [0.0, 1.0] } else { [gm::cos(angle), gm::sin(angle)] };
            let steps = (len * 2.0).ceil();
            if steps == 0.0 { continue; }
            let index = strokes.len() as f32;
            strokes.push([x, y, len, steps]);
            strokes.push([dir[0], dir[1], 0.0, 0.0]);
            let end = [x + dir[0] * len, y + dir[1] * len];
            let row = |v: f32| (v / cell).floor() as i64;
            for cy in row(y.min(end[1]) - reach)..=row(y.max(end[1]) + reach) {
                // The part of the stroke within reach of this row of cells.
                let (lo, hi) = (cy as f32 * cell - reach, (cy + 1) as f32 * cell + reach);
                let (t0, t1) = if dir[1].abs() * len < 1e-3 { (0.0, 1.0) } else {
                    let (a, b) = ((lo - y) / (dir[1] * len), (hi - y) / (dir[1] * len));
                    (a.min(b).clamp(0.0, 1.0), a.max(b).clamp(0.0, 1.0))
                };
                let (xa, xb) = (x + dir[0] * len * t0, x + dir[0] * len * t1);
                for cx in row(xa.min(xb) - reach)..=row(xa.max(xb) + reach) {
                    let g = grid as i64;
                    let (wx, wy) = (cx.rem_euclid(g), cy.rem_euclid(g));
                    entries[(wy * g + wx) as usize].push([index, (cx - wx) as f32 * cell, (cy - wy) as f32 * cell]);
                    total += 1;
                }
            }
            if self.data.len() + strokes.len() + total > room { return Err(format!("bake: {count} strokes do not fit the recipe data texture")); }
        }
        let table = self.data.len() + grid * grid;
        let first_stroke = (table + total) as f32;
        let mut at = table;
        for list in &entries { self.data.push([at as f32, list.len() as f32, 0.0, 0.0]); at += list.len(); }
        self.data.extend(entries.iter().flatten().map(|[s, x, y]| [first_stroke + s, *x, *y, 0.0]));
        self.data.extend(strokes);
        Ok(())
    }
}

fn halves(seed: u32) -> (f32, f32) { ((seed >> 16) as f32, (seed & 0xffff) as f32) }

/// Cells a side of a stroke grid: 32 texels each, a power of two of them.
fn stroke_grid(n: usize) -> usize { (n / 32).max(1) }

fn same_cells(a: &Node, b: &Node) -> bool {
    let whole = |n: &Node| { let mut n = n.clone(); if let Node::Cells { channel, .. } = &mut n { *channel = Channel::Height; } n };
    matches!(b, Node::Cells { .. }) && whole(a) == whole(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_texture_recipe::Outputs;

    fn program(nodes: Vec<Node>, height: usize) -> Program {
        let mut p = Program { size: 65, seed: 1, nodes, outputs: None, ageing: [0.0; 4] };
        p.nodes.push(Node::Color([0.5; 3]));
        p.outputs = Some(Outputs { base_color: p.nodes.len() - 1, height, roughness: height, alpha: None, normal_strength: 1.0 });
        p
    }
    fn noise(seed: u32) -> Node { Node::Noise { kind: Noise::Fbm, scale: 4, octaves: 3, seed } }

    #[test]
    fn pointwise_chains_fuse_and_filters_take_tiles() {
        let chain = program(vec![noise(1), Node::Invert(0), Node::Levels { a: 1, lo: 0.1, hi: 0.9, gamma: 1.0 }], 2);
        let plan = lower(&chain, 64, None).unwrap();
        assert_eq!(plan.steps.len(), 2, "one pass for the fields and one for the colour: {:?}", plan.steps);
        let warped = program(vec![noise(1), noise(2), Node::Warp { a: 0, by: 1, amount: 0.1 }, Node::Invert(2)], 3);
        assert_eq!(lower(&warped, 64, None).unwrap().steps.len(), 4, "the warp's two inputs, then the same two");
    }

    #[test]
    fn a_wide_or_long_graph_splits_and_still_ends() {
        // Forty noises alive at once, and a hundred operations in a row.
        let mut nodes: Vec<Node> = (0..40).map(noise).collect();
        let mut top = 0;
        for i in 1..40 { nodes.push(Node::Blend { a: top, b: i, mode: Blend::Max, amount: 1.0, mask: None }); top = nodes.len() - 1; }
        for _ in 0..100 { nodes.push(Node::Invert(top)); top = nodes.len() - 1; }
        let plan = lower(&program(nodes, top), 64, None).unwrap();
        assert!(plan.steps.len() > 3);
        let mut written = BTreeSet::new();
        for step in &plan.steps {
            let (reads, to) = match step { Step::Run { sources, to, count, .. } => { assert!(*count <= INSTRUCTIONS && sources.len() <= SOURCES); (sources.clone(), *to) } Step::Blur { from, to, .. } => (vec![*from], *to) };
            assert!(reads.iter().all(|t| written.contains(t)), "a step reads only what an earlier one wrote");
            assert!(written.insert(to), "each tile is written once");
        }
    }

    #[test]
    fn blur_digits_cover_the_box_once() {
        for n in [16, 256, 2048] { for radius in [0.02f32, 0.13, 1.0] {
            let plan = lower(&program(vec![noise(1), Node::Blur { a: 0, radius }], 1), n, None).unwrap();
            let digits: Vec<_> = plan.steps.iter().filter_map(|s| match s { Step::Blur { vertical: false, digit, .. } => Some(*digit), _ => None }).collect();
            let r = (radius * n as f32).round() as usize;
            let mut at = 0.0;
            for d in &digits { assert_eq!(d.covered, at); at += d.digit * d.stride; }
            assert_eq!(at as usize, if r == 0 { 0 } else { 2 * r + 1 }, "{n} {radius}");
        } }
    }

    #[test]
    fn a_size_that_is_no_power_of_two_is_refused() {
        assert!(lower(&program(vec![noise(1)], 0), 48, None).is_err());
        assert!(lower(&program(vec![noise(1)], 0), 2, None).is_err());
    }
}
