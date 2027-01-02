//! Procedural texture recipes as data: a graph of noise, cell, stroke, filter
//! and colour nodes, the recorder that builds one from named calls, and the CPU
//! evaluator that turns it into tileable maps. Recording validates types without
//! allocating texels; evaluation is worker-thread work.
//!
//! [`placement`] is the other half of ageing: what depends on where a surface
//! stands (rain, run-off below ledges, crevices), per vertex and never in a tile.

#![forbid(unsafe_code)]

mod evaluate;
mod hasher;
pub mod noise;
pub mod placement;
mod preview;
mod record;

pub use evaluate::{run_inline, Run, Stage, TextureSet};
pub use hasher::Hasher64;
pub use preview::{MapKind, RecipeMap, PREVIEW_SIZE};

use std::sync::Arc;

/// The largest side a recipe is made at.
pub const MAX_SIZE: u32 = 2048;

/// Values crossing the Splash boundary. References have already passed the
/// VM's builder-ownership check; their type and index are checked on recording.
#[derive(Clone, Debug)]
pub enum Value {
    Nil,
    Number(f64),
    Text(String),
    Vector([f32; 2]),
    Rgb([f32; 3]),
    Field(usize),
    Color(usize),
    List(Vec<Value>),
    Object(Vec<(String, Value)>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Noise { Value, Perlin, Fbm, Worley }
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cells { Bricks, Tiles, Planks, Hex, Voronoi }
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Channel { Height, Id, Edge }
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Blend { Mix, Add, Multiply, Max, Min, Overlay, Height }

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Noise { kind: Noise, scale: u32, octaves: u32, seed: u32 },
    Cells { kind: Cells, count: [u32; 2], gap: f32, bevel: f32, jitter: f32, seed: u32, channel: Channel },
    Gradient([f32; 2]),
    Speckle { density: f32, size: f32, seed: u32 },
    Scratches { count: u32, length: f32, seed: u32 },
    Cracks { scale: u32, width: f32, seed: u32 },
    Drips { count: u32, length: f32, seed: u32 },
    Blend { a: usize, b: usize, mode: Blend, amount: f32, mask: Option<usize> },
    Levels { a: usize, lo: f32, hi: f32, gamma: f32 },
    Invert(usize),
    Threshold { a: usize, at: f32, soft: f32 },
    Warp { a: usize, by: usize, amount: f32 },
    Blur { a: usize, radius: f32 },
    SlopeBlur { a: usize, by: usize, amount: f32 },
    Const(f32),
    Colorize { a: usize, ramp: Vec<(f32, [f32; 3])> },
    Color([f32; 3]),
    MixColor { a: usize, b: usize, mask: usize },
}

impl Node {
    pub fn is_color(&self) -> bool { matches!(self, Self::Colorize { .. } | Self::Color(_) | Self::MixColor { .. }) }
    /// The nodes this one reads, all recorded before it.
    pub fn inputs(&self) -> Vec<usize> {
        match self {
            Self::Blend { a, b, mask, .. } => { let mut v = vec![*a, *b]; v.extend(mask); v }
            Self::Levels { a, .. } | Self::Invert(a) | Self::Threshold { a, .. } | Self::Blur { a, .. } | Self::Colorize { a, .. } => vec![*a],
            Self::Warp { a, by, .. } | Self::SlopeBlur { a, by, .. } => vec![*a, *by],
            Self::MixColor { a, b, mask } => vec![*a, *b, *mask],
            _ => Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Outputs {
    pub base_color: usize,
    pub height: usize,
    pub roughness: usize,
    /// Coverage for models' base-colour alpha; `None` is opaque.
    pub alpha: Option<usize>,
    pub normal_strength: f32,
}

impl Outputs {
    /// Every node an output reads.
    pub fn nodes(&self) -> impl Iterator<Item = usize> {
        [self.base_color, self.height, self.roughness].into_iter().chain(self.alpha)
    }
}

/// Immutable once published. Names and VM handle identities are not content.
#[derive(Clone, Debug, PartialEq)]
pub struct Program {
    pub size: u32,
    pub seed: u32,
    pub nodes: Vec<Node>,
    pub outputs: Option<Outputs>,
    /// How a surface of it ages where it stands: streaks, grime and damp
    /// (0..1) and metres of splash-back. No texel depends on it, so neither
    /// does [`Program::hash`].
    pub ageing: [f32; 4],
}

impl Program {
    pub fn new(size: u32, seed: u32) -> Self { Self { size, seed, nodes: Vec::new(), outputs: None, ageing: [0.0; 4] } }
    pub fn validate(&self) -> Result<&Outputs, String> {
        let out = self.outputs.as_ref().ok_or("build: out: call t.out({...}) before t.build()")?;
        for (arg, index, color) in [("base_color", out.base_color, true), ("height", out.height, false), ("roughness", out.roughness, false)] {
            if self.nodes.get(index).is_none_or(|n| n.is_color() != color) { return Err(format!("out: {arg}: invalid handle")); }
        }
        if out.alpha.is_some_and(|i| self.nodes.get(i).is_none_or(Node::is_color)) { return Err("out: alpha: invalid handle".into()); }
        for (index, node) in self.nodes.iter().enumerate() {
            if node.inputs().iter().any(|&i| i >= index) { return Err(format!("build: node {index}: inputs must refer to earlier nodes")); }
        }
        Ok(out)
    }

    pub fn hash(&self) -> u64 {
        let mut h = Hasher64::default();
        h.str("texture-program-v1").u64(self.size as u64).u64(self.seed as u64).u64(self.nodes.len() as u64);
        for node in &self.nodes {
            match node {
                Node::Noise { kind, scale, octaves, seed } => { h.str("noise").u64(*kind as u64).u64(*scale as u64).u64(*octaves as u64).u64(*seed as u64); }
                Node::Cells { kind, count, gap, bevel, jitter, seed, channel } => { h.str("cells").u64(*kind as u64).u64(count[0] as u64).u64(count[1] as u64).f32(*gap).f32(*bevel).f32(*jitter).u64(*seed as u64).u64(*channel as u64); }
                Node::Gradient(dir) => { h.str("gradient").f32(dir[0]).f32(dir[1]); }
                Node::Speckle { density, size, seed } => { h.str("speckle").f32(*density).f32(*size).u64(*seed as u64); }
                Node::Scratches { count, length, seed } | Node::Drips { count, length, seed } => { h.str(if matches!(node, Node::Drips { .. }) { "drips" } else { "scratches" }).u64(*count as u64).f32(*length).u64(*seed as u64); }
                Node::Cracks { scale, width, seed } => { h.str("cracks").u64(*scale as u64).f32(*width).u64(*seed as u64); }
                Node::Blend { a, b, mode, amount, mask } => { h.str("blend").u64(*a as u64).u64(*b as u64).u64(*mode as u64).f32(*amount).u64(mask.map_or(u64::MAX, |i| i as u64)); }
                Node::Levels { a, lo, hi, gamma } => { h.str("levels").u64(*a as u64).f32(*lo).f32(*hi).f32(*gamma); }
                Node::Invert(a) => { h.str("invert").u64(*a as u64); }
                Node::Threshold { a, at, soft } => { h.str("threshold").u64(*a as u64).f32(*at).f32(*soft); }
                Node::Warp { a, by, amount } | Node::SlopeBlur { a, by, amount } => { h.str(if matches!(node, Node::Warp { .. }) { "warp" } else { "slope_blur" }).u64(*a as u64).u64(*by as u64).f32(*amount); }
                Node::Blur { a, radius } => { h.str("blur").u64(*a as u64).f32(*radius); }
                Node::Const(v) => { h.str("const").f32(*v); }
                Node::Colorize { a, ramp } => { h.str("colorize").u64(*a as u64).u64(ramp.len() as u64); for (at, c) in ramp { h.f32(*at); for v in c { h.f32(*v); } } }
                Node::Color(c) => { h.str("color"); for v in c { h.f32(*v); } }
                Node::MixColor { a, b, mask } => { h.str("mix_color").u64(*a as u64).u64(*b as u64).u64(*mask as u64); }
            }
        }
        if let Some(o) = &self.outputs { h.str("out").u64(o.base_color as u64).u64(o.height as u64).u64(o.roughness as u64).f32(o.normal_strength);
            // Appended only when authored, so opaque graphs keep their keys.
            if let Some(alpha) = o.alpha { h.str("alpha").u64(alpha as u64); }
        }
        h.finish()
    }
}
