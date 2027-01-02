//! Finds faces in a picture with UltraFace RFB-320, read from its ONNX file. Of ONNX it knows the few
//! operators this network has; all shapes are worked out and checked once, when the file is read, so that
//! a broken or hostile file is an error then and nothing can fail later.
//!
//! Reads the float file and the one with 8 bit weights. The latter is worked out in floats too: its weights are
//! turned back into floats, and its rounding of the values in between is left out.
//!
//! [`UltraFace`] holds the weights and never changes. All that a picture needs is in an [`UltraFaceScratch`], where
//! values that are not alive at the same time share their memory.

use crate::math::exp_f32;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

/// What a file may ask for at most: floats in one value, and in all of the weights and the scratch memory, steps, and
/// multiplications in a run. A few times what this network needs.
pub const MOST_FLOATS: usize = 1 << 20;
pub const MOST_HELD: usize = 1 << 22;
pub const MOST_STEPS: usize = 1000;
pub const MOST_WORK: usize = 1_000_000_000;

pub const WIDTH: usize = 320;
pub const HEIGHT: usize = 240;
const PIXELS: usize = WIDTH * HEIGHT;
/// More faces than these are left out, the least sure ones first.
pub const MAX_FACES: usize = 8;
/// The side of a cell of each output grid, and of the faces it looks for there, in pixels.
const GRIDS: [(usize, &[f32]); 4] = [(8, &[10., 16., 24.]), (16, &[32., 48.]), (32, &[64., 96.]), (64, &[128., 192., 256.])];
/// How far a face may be from its cell's middle, and in size, in the network's units.
const CENTER_VARIANCE: f32 = 0.1;
const SIZE_VARIANCE: f32 = 0.2;
/// How sure it must be, and how much of two faces may be the same place.
const LEAST_SCORE: f32 = 0.7;
/// Below the difference of the two outputs that means [`LEAST_SCORE`], ln(0.7 / 0.3): most cells end here.
const LEAST_MARGIN: f32 = 0.84;
const MOST_OVERLAP: f32 = 0.3;

// ---- The file ----

/// A field of a protobuf message.
enum Wire<'a> {
    Int(u64),
    Bytes(&'a [u8]),
    /// Four or eight bytes of a number.
    Fixed(&'a [u8]),
}

struct Fields<'a>(&'a [u8]);

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (first, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(first & 127) << shift;
        if first & 128 == 0 {
            return Some(value);
        }
    }
    None
}

impl<'a> Fields<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(taken)
    }

    fn read(&mut self) -> Option<(u64, Wire<'a>)> {
        let key = varint(&mut self.0)?;
        let wire = match key & 7 {
            0 => Wire::Int(varint(&mut self.0)?),
            1 => Wire::Fixed(self.take(8)?),
            2 => {
                let len = usize::try_from(varint(&mut self.0)?).ok()?;
                Wire::Bytes(self.take(len)?)
            }
            5 => Wire::Fixed(self.take(4)?),
            _ => return None,
        };
        Some((key >> 3, wire))
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = Result<(u64, Wire<'a>), String>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        Some(self.read().ok_or_else(|| {
            self.0 = &[];
            "the file is broken".into()
        }))
    }
}

fn text(bytes: &[u8]) -> Result<&str, String> {
    core::str::from_utf8(bytes).map_err(|_| "a name in the file is no text".into())
}

/// A repeated number, packed or one by one.
fn numbers(wire: Wire, out: &mut Vec<i64>) -> Result<(), String> {
    match wire {
        Wire::Int(value) => out.push(value as i64),
        Wire::Bytes(mut bytes) => while !bytes.is_empty() {
            out.push(varint(&mut bytes).ok_or("a list of numbers is broken")? as i64);
        }
        Wire::Fixed(_) => return Err("a list of numbers has another type".into()),
    }
    Ok(())
}

/// The types of a tensor's numbers in the file.
mod kind {
    pub const F32: u64 = 1;
    pub const U8: u64 = 2;
    pub const I8: u64 = 3;
    pub const I32: u64 = 6;
    pub const I64: u64 = 7;
}

/// A constant of the file: floats, or whole numbers of any type.
#[derive(Clone, Default)]
struct Tensor {
    dims: Vec<usize>,
    floats: Vec<f32>,
    ints: Vec<i64>,
}

impl Tensor {
    /// The numbers that 8 bit ones stand for. `self` may hold floats already.
    fn dequantized(&self, scale: &[f32], zero: Option<&[i64]>, axis: usize) -> Result<Self, String> {
        if !self.floats.is_empty() {
            return Ok(self.clone());
        }
        let steps = if scale.len() == 1 { 1 } else { *self.dims.get(axis).ok_or("scales for no axis")? };
        if scale.len() != steps || zero.is_some_and(|zero| zero.len() != steps) {
            return Err("scales that do not fit".into());
        }
        // Numbers in a row that share their scale.
        let run = if steps == 1 { self.ints.len() } else { self.dims[axis + 1..].iter().product() };
        let floats: Vec<f32> = self.ints.iter().enumerate().map(|(i, value)| {
            let step = i / run.max(1) % steps;
            value.saturating_sub(zero.map_or(0, |zero| zero[step])) as f32 * scale[step]
        }).collect();
        if floats.iter().any(|v| !v.is_finite()) {
            return Err("a scale that makes no sense".into());
        }
        Ok(Self { dims: self.dims.clone(), floats, ints: vec![] })
    }
}

fn size_of(dims: &[usize]) -> Result<usize, String> {
    let size = dims.iter().try_fold(1usize, |all, dim| all.checked_mul(*dim));
    size.filter(|size| (1..=MOST_FLOATS).contains(size)).ok_or_else(|| format!("a value of the shape {dims:?}"))
}

fn sizes(numbers: &[i64]) -> Result<Vec<usize>, String> {
    numbers.iter().map(|value| usize::try_from(*value).map_err(|_| format!("a size of {value}"))).collect()
}

fn tensor(bytes: &[u8]) -> Result<(&str, Tensor), String> {
    let (mut name, mut dims, mut kind, mut raw, mut out) = ("", vec![], 0, None, Tensor::default());
    for field in Fields(bytes) {
        match field? {
            (1, wire) => numbers(wire, &mut dims)?,
            (2, Wire::Int(value)) => kind = value,
            (4, Wire::Bytes(bytes) | Wire::Fixed(bytes)) => out.floats.extend(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b))),
            (5 | 7, wire) => numbers(wire, &mut out.ints)?,
            (8, Wire::Bytes(bytes)) => name = text(bytes)?,
            (9, Wire::Bytes(bytes)) => raw = Some(bytes),
            _ => {}
        }
    }
    out.dims = sizes(&dims)?;
    let size = size_of(&out.dims)?;
    if let Some(raw) = raw {
        match kind {
            kind::F32 => out.floats = raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect(),
            kind::U8 => out.ints = raw.iter().map(|b| i64::from(*b)).collect(),
            kind::I8 => out.ints = raw.iter().map(|b| i64::from(*b as i8)).collect(),
            kind::I32 => out.ints = raw.as_chunks::<4>().0.iter().map(|b| i64::from(i32::from_le_bytes(*b))).collect(),
            kind::I64 => out.ints = raw.as_chunks::<8>().0.iter().map(|b| i64::from_le_bytes(*b)).collect(),
            _ => {}
        }
    }
    let (has, other) = match kind {
        kind::F32 => (out.floats.len(), out.ints.len()),
        kind::U8 | kind::I8 | kind::I32 | kind::I64 => (out.ints.len(), out.floats.len()),
        _ => return Err(format!("{name:?} has numbers of the type {kind}")),
    };
    if has != size || other != 0 || out.floats.iter().any(|v| !v.is_finite()) {
        return Err(format!("{name:?} does not hold what it says"));
    }
    Ok((name, out))
}

/// The shape of a graph's input: its name and sizes.
fn input(bytes: &[u8]) -> Result<(&str, Vec<usize>), String> {
    let (mut name, mut dims) = ("", vec![]);
    for field in Fields(bytes) {
        match field? {
            (1, Wire::Bytes(bytes)) => name = text(bytes)?,
            // A type, of a tensor, with a shape, of dimensions, with a value.
            (2, Wire::Bytes(of)) => for tensor in within(of, 1)? {
                for shape in within(tensor, 2)? {
                    for dim in within(shape, 1)? {
                        let value = Fields(dim).find_map(|field| if let Ok((1, Wire::Int(value))) = field { Some(value) } else { None });
                        dims.push(value.and_then(|value| usize::try_from(value).ok()).ok_or("an input without a fixed size")?);
                    }
                }
            },
            _ => {}
        }
    }
    Ok((name, dims))
}

/// The messages in the field `of`.
fn within(bytes: &[u8], of: u64) -> Result<Vec<&[u8]>, String> {
    Fields(bytes).filter_map(|field| match field {
        Ok((number, Wire::Bytes(bytes))) if number == of => Some(Ok(bytes)),
        Ok(_) => None,
        Err(e) => Some(Err(e)),
    }).collect()
}

fn name_of(bytes: &[u8]) -> Result<&str, String> {
    text(within(bytes, 1)?.first().ok_or("an output without a name")?)
}

#[derive(Default)]
struct Node<'a> {
    op: &'a str,
    from: Vec<&'a str>,
    to: Vec<&'a str>,
    ints: BTreeMap<&'a str, Vec<i64>>,
    value: Option<Tensor>,
}

impl<'a> Node<'a> {
    fn read(bytes: &'a [u8]) -> Result<Self, String> {
        let mut out = Self::default();
        for field in Fields(bytes) {
            match field? {
                (1, Wire::Bytes(name)) => out.from.push(text(name)?),
                (2, Wire::Bytes(name)) => out.to.push(text(name)?),
                (4, Wire::Bytes(name)) => out.op = text(name)?,
                (5, Wire::Bytes(attribute)) => {
                    let (mut name, mut ints) = ("", vec![]);
                    for field in Fields(attribute) {
                        match field? {
                            (1, Wire::Bytes(bytes)) => name = text(bytes)?,
                            (3 | 8, wire) => numbers(wire, &mut ints)?,
                            // Padding by a rule's name.
                            (4, Wire::Bytes(rule)) if rule != b"NOTSET" => return Err(format!("{:?} works by a rule", out.op)),
                            (5, Wire::Bytes(bytes)) => out.value = Some(tensor(bytes)?.1),
                            _ => {}
                        }
                    }
                    out.ints.insert(name, ints);
                }
                _ => {}
            }
        }
        Ok(out)
    }

    /// An attribute of `N` numbers, or its default.
    fn sizes<const N: usize>(&self, name: &str, default: [usize; N]) -> Result<[usize; N], String> {
        let Some(ints) = self.ints.get(name) else { return Ok(default) };
        let ints = sizes(ints)?;
        ints.iter().all(|v| *v <= 4096).then_some(ints).and_then(|ints| ints.try_into().ok()).ok_or_else(|| format!("{:?} has a strange {name}", self.op))
    }
}

// ---- Convolutions ----

/// How the kernel lies along one side of the picture.
#[derive(Clone, Copy)]
struct Along {
    from: usize,
    to: usize,
    kernel: usize,
    stride: usize,
    dilation: usize,
    before: usize,
}

impl Along {
    fn new(from: usize, [kernel, stride, dilation, before, after]: [usize; 5]) -> Option<Self> {
        let covered = dilation.checked_mul(kernel.checked_sub(1)?)?;
        let room = (from + before + after).checked_sub(covered + 1)?;
        (stride > 0 && dilation > 0).then(|| Self { from, to: room / stride + 1, kernel, stride, dilation, before })
    }

    /// The outputs that kernel value `k` has an input for, and the input of the first of them.
    fn reach(&self, k: usize) -> (core::ops::Range<usize>, usize) {
        let ahead = k * self.dilation;
        let first = self.before.saturating_sub(ahead).div_ceil(self.stride);
        let end = (self.from + self.before).saturating_sub(ahead).div_ceil(self.stride).min(self.to);
        (first..end.max(first), first * self.stride + ahead - self.before.min(first * self.stride + ahead))
    }

    /// The input that kernel value `k` has for an output.
    fn input(&self, at: usize, k: usize) -> Option<usize> {
        (at * self.stride + k * self.dilation).checked_sub(self.before).filter(|at| *at < self.from)
    }

    /// Adds one line of the input, weighed by one line of the kernel, to one of the output.
    fn add(&self, from: &[f32], weights: &[f32], to: &mut [f32]) {
        if let (&[a, b, c], 1 | 2) = (weights, self.stride) {
            return self.add_three(from, [a, b, c], to);
        }
        for (k, weight) in weights.iter().enumerate() {
            let (outputs, first) = self.reach(k);
            if !outputs.is_empty() {
                to[outputs].iter_mut().zip(from[first..].iter().step_by(self.stride)).for_each(|(to, from)| *to += weight * from);
            }
        }
    }

    /// The common kernel of three, whose values are added at once wherever all have an input.
    fn add_three(&self, from: &[f32], [a, b, c]: [f32; 3], to: &mut [f32]) {
        let (start, first) = self.reach(0);
        let start = start.start;
        let count = self.reach(2).0.end.saturating_sub(start);
        let mut done = 0;
        if count > 0 {
            let to = &mut to[start..start + count];
            let (x, y, z) = (&from[first..], &from[first + self.dilation..], &from[first + 2 * self.dilation..]);
            if self.stride == 1 {
                done = count;
                for (((to, x), y), z) in to.iter_mut().zip(x).zip(y).zip(z) {
                    *to += a * x + b * y + c * z;
                }
            } else {
                // The last one's input may lack the second of its pair.
                let (x, y, z) = (x.as_chunks::<2>().0, y.as_chunks::<2>().0, z.as_chunks::<2>().0);
                done = count.min(z.len());
                for (((to, x), y), z) in to.iter_mut().zip(x).zip(y).zip(z) {
                    *to += a * x[0] + b * y[0] + c * z[0];
                }
            }
        }
        for at in (0..start.min(self.to)).chain(start + done..self.to) {
            for (k, weight) in [a, b, c].into_iter().enumerate() {
                to[at] += self.input(at, k).map_or(0., |i| weight * from[i]);
            }
        }
    }
}

/// Pixels and output channels that a kernel of one works out at a time: their sums stay in registers.
const BLOCK: usize = 8;
const QUAD: usize = 4;

enum Weights {
    Plain(Vec<f32>),
    /// Of a kernel of one that mixes all channels. For each [`QUAD`] of output channels: theirs, input by input.
    Mix(Vec<[f32; QUAD]>),
}

/// A convolution, channels first.
struct Conv {
    weights: Weights,
    bias: Vec<f32>,
    /// Input channels that an output channel looks at, and output channels that look at the same.
    looks_at: usize,
    of_group: usize,
    down: Along,
    across: Along,
}

impl Conv {
    fn new(weights: Vec<f32>, bias: Vec<f32>, [looks_at, of_group]: [usize; 2], down: Along, across: Along) -> Self {
        let is_mix = of_group == bias.len() && [down, across].iter().all(|along| (along.kernel, along.stride, along.from) == (1, 1, along.to));
        let weights = if is_mix {
            let weight = |made: usize, seen: usize| weights.get(made * looks_at + seen).copied().unwrap_or(0.);
            let quads = 0..bias.len().div_ceil(QUAD);
            Weights::Mix(quads.flat_map(|quad| (0..looks_at).map(move |seen| (quad, seen))).map(|(quad, seen)| core::array::from_fn(|i| weight(quad * QUAD + i, seen))).collect())
        } else {
            Weights::Plain(weights)
        };
        Self { weights, bias, looks_at, of_group, down, across }
    }

    fn run(&self, input: &[f32], out: &mut [f32], panel: &mut [[f32; BLOCK]]) {
        let (seen, made) = (self.down.from * self.across.from, self.down.to * self.across.to);
        let weights = match &self.weights {
            Weights::Plain(weights) => weights,
            Weights::Mix(weights) => return self.mix(weights, input, out, made, &mut panel[..self.looks_at]),
        };
        let lines = self.down.kernel * self.across.kernel;
        for (i, (plane, bias)) in out.chunks_exact_mut(made).zip(&self.bias).enumerate() {
            let input = &input[i / self.of_group * self.looks_at * seen..][..self.looks_at * seen];
            let kernels = &weights[i * self.looks_at * lines..][..self.looks_at * lines];
            for (row, to) in plane.chunks_exact_mut(self.across.to).enumerate() {
                to.fill(*bias);
                for (from, kernel) in input.chunks_exact(seen).zip(kernels.chunks_exact(lines)) {
                    for (k, line) in kernel.chunks_exact(self.across.kernel).enumerate() {
                        let Some(at) = self.down.input(row, k) else { continue };
                        self.across.add(&from[at * self.across.from..][..self.across.from], line, to);
                    }
                }
            }
        }
    }

    /// The common case of a kernel of one: each output mixes all inputs.
    fn mix(&self, weights: &[[f32; QUAD]], input: &[f32], out: &mut [f32], size: usize, panel: &mut [[f32; BLOCK]]) {
        for start in (0..size).step_by(BLOCK) {
            let len = BLOCK.min(size - start);
            for (block, plane) in panel.iter_mut().zip(input.chunks_exact(size)) {
                if let Some(whole) = plane[start..].first_chunk() {
                    *block = *whole;
                } else {
                    block[..len].copy_from_slice(&plane[start..]);
                }
            }
            for (quad, weights) in weights.chunks_exact(self.looks_at).enumerate() {
                let bias = core::array::from_fn(|i| self.bias.get(quad * QUAD + i).copied().unwrap_or(0.));
                let sums = mix_block(panel, weights, &bias);
                for (sums, plane) in sums.iter().zip(out[quad * QUAD * size..].chunks_exact_mut(size)) {
                    if let Some(whole) = plane[start..].first_chunk_mut() {
                        *whole = *sums;
                    } else {
                        plane[start..].copy_from_slice(&sums[..len]);
                    }
                }
            }
        }
    }
}

/// Out of line, with nothing else for the registers to hold, and by index, as a build without optimisation between its
/// parts calls an iterator's functions: otherwise this is not vectorised.
#[inline(never)]
fn mix_block(panel: &[[f32; BLOCK]], weights: &[[f32; QUAD]], bias: &[f32; QUAD]) -> [[f32; BLOCK]; QUAD] {
    let (mut a, mut b, mut c, mut d) = ([bias[0]; BLOCK], [bias[1]; BLOCK], [bias[2]; BLOCK], [bias[3]; BLOCK]);
    let mut at = 0;
    while at < panel.len() && at < weights.len() {
        let (from, weights) = (&panel[at], &weights[at]);
        add_block(&mut a, from, weights[0]);
        add_block(&mut b, from, weights[1]);
        add_block(&mut c, from, weights[2]);
        add_block(&mut d, from, weights[3]);
        at += 1;
    }
    [a, b, c, d]
}

#[inline(always)]
fn add_block(to: &mut [f32; BLOCK], from: &[f32; BLOCK], weight: f32) {
    let mut i = 0;
    while i < BLOCK {
        to[i] += weight * from[i];
        i += 1;
    }
}

// ---- The network ----

/// What makes a value out of earlier ones, which it names by their place.
enum Step {
    Conv(usize, Conv),
    Relu(usize),
    Scale(usize, f32),
    Add(usize, usize),
    /// Channels first to channels last; how many.
    Turn(usize, usize),
    Join(Vec<usize>),
}

impl Step {
    fn for_each_input(&self, mut f: impl FnMut(usize)) {
        match self {
            Self::Conv(from, _) | Self::Relu(from) | Self::Scale(from, _) | Self::Turn(from, _) => f(*from),
            Self::Add(a, b) => [*a, *b].into_iter().for_each(f),
            Self::Join(parts) => parts.iter().copied().for_each(f),
        }
    }

    /// Works on each number alone, so that the result may take its input's place.
    fn is_by_number(&self) -> bool {
        matches!(self, Self::Relu(_) | Self::Scale(..))
    }
}

/// The network. Value 0 is the picture, value `n` is made by step `n - 1`.
struct Net {
    steps: Vec<Step>,
    /// How long each value is, and which of the scratch memory's buffers has it.
    lens: Vec<usize>,
    buffers: Vec<usize>,
    buffer_lens: Vec<usize>,
    /// The most channels that a [`Weights::Mix`] looks at.
    panel: usize,
    input_shape: Vec<usize>,
    /// Each output's value and shape.
    outputs: Vec<(usize, Vec<usize>)>,
}

/// A value and its shape by its name. Names of the same numbers, as after a Reshape, share the value.
type Places<'a> = BTreeMap<&'a str, (usize, Vec<usize>)>;
type Constants<'a> = BTreeMap<&'a str, Tensor>;

enum Made {
    By(Step, Vec<usize>),
    /// The value that is there already, in another shape.
    Same(usize, Vec<usize>),
    Constant(Tensor),
}

impl Net {
    fn read(file: &[u8]) -> Result<Self, String> {
        let [graph] = within(file, 7)?[..] else { return Err("there is no network in the file".into()) };
        let mut constants = Constants::new();
        for bytes in within(graph, 5)? {
            let (name, tensor) = tensor(bytes)?;
            constants.insert(name, tensor);
        }
        let inputs = within(graph, 11)?.into_iter().map(input).collect::<Result<Vec<_>, _>>()?;
        let mut open = inputs.into_iter().filter(|(name, _)| !constants.contains_key(name));
        let (Some((name, shape)), None) = (open.next(), open.next()) else { return Err("the network does not take one picture".into()) };
        let mut net = Self { steps: vec![], lens: vec![size_of(&shape)?], buffers: vec![], buffer_lens: vec![], panel: 0, input_shape: shape.clone(), outputs: vec![] };
        let (mut places, mut work, mut held) = (Places::from([(name, (0, shape))]), 0usize, 0usize);
        let nodes = within(graph, 1)?;
        if nodes.len() > MOST_STEPS {
            return Err(format!("{} steps", nodes.len()));
        }
        for bytes in nodes {
            let mut node = Node::read(bytes)?;
            let [to] = node.to[..] else { return Err(format!("{:?} has {} results", node.op, node.to.len())) };
            let (step, shape) = match make(&mut node, &places, &mut constants).map_err(|why| format!("{to}: {why}"))? {
                Made::By(step, shape) => (step, shape),
                Made::Same(value, shape) => {
                    places.insert(to, (value, shape));
                    continue;
                }
                Made::Constant(tensor) => {
                    constants.insert(to, tensor);
                    continue;
                }
            };
            let size = size_of(&shape).map_err(|why| format!("{to}: {why}"))?;
            let mut each = 1;
            if let Step::Conv(_, conv) = &step {
                each = conv.looks_at.saturating_mul(conv.down.kernel * conv.across.kernel);
                held = held.saturating_add(each.saturating_mul(conv.bias.len().next_multiple_of(QUAD)));
                if let Weights::Mix(_) = conv.weights {
                    net.panel = net.panel.max(conv.looks_at);
                }
            }
            work = work.saturating_add(size.saturating_mul(each));
            if work > MOST_WORK || held > MOST_HELD {
                return Err("it asks for too much work".into());
            }
            net.steps.push(step);
            net.lens.push(size);
            places.insert(to, (net.steps.len(), shape));
        }
        for bytes in within(graph, 12)? {
            let name = name_of(bytes)?;
            net.outputs.push(places.get(name).cloned().ok_or_else(|| format!("nothing makes {name:?}"))?);
        }
        net.share_buffers();
        if net.buffer_lens.iter().sum::<usize>() + net.panel * BLOCK + held > MOST_HELD {
            return Err("it asks for too much memory".into());
        }
        Ok(net)
    }

    /// Gives every value a buffer. One whose value no later step reads is taken again.
    fn share_buffers(&mut self) {
        let mut last_read = vec![0; self.lens.len()];
        for (i, step) in self.steps.iter().enumerate() {
            step.for_each_input(|from| last_read[from] = i);
        }
        for (output, _) in &self.outputs {
            last_read[*output] = usize::MAX;
        }
        let mut free = vec![];
        self.buffers.push(0);
        self.buffer_lens.push(self.lens[0]);
        for (i, step) in self.steps.iter().enumerate() {
            let len = self.lens[i + 1];
            let mut ended = vec![];
            step.for_each_input(|from| if last_read[from] == i && !ended.contains(&self.buffers[from]) { ended.push(self.buffers[from]) });
            let buffer = if step.is_by_number() && !ended.is_empty() {
                ended.remove(0)
            } else {
                // The smallest that is long enough, or else the longest, which then grows.
                let lens = &self.buffer_lens;
                let best = (0..free.len()).min_by_key(|at| { let has: usize = lens[free[*at]]; if has >= len { (0, has) } else { (1, usize::MAX - has) } });
                best.map(|at| free.swap_remove(at)).unwrap_or_else(|| {
                    self.buffer_lens.push(0);
                    self.buffer_lens.len() - 1
                })
            };
            self.buffer_lens[buffer] = self.buffer_lens[buffer].max(len);
            self.buffers.push(buffer);
            free.append(&mut ended);
            // A result that nobody reads.
            if last_read[i + 1] == 0 {
                free.push(buffer);
            }
        }
    }

    fn scratch(&self) -> Result<(Vec<Vec<f32>>, Vec<[f32; BLOCK]>), String> {
        fn room<T: Clone>(len: usize, zero: T) -> Result<Vec<T>, String> {
            let mut out = Vec::new();
            out.try_reserve_exact(len).map_err(|_| "no memory for the pictures in between")?;
            out.resize(len, zero);
            Ok(out)
        }
        let buffers = self.buffer_lens.iter().map(|len| room(*len, 0.)).collect::<Result<_, _>>()?;
        Ok((buffers, room(self.panel, [0.; BLOCK])?))
    }

    fn value<'a>(&self, buffers: &'a [Vec<f32>], value: usize) -> &'a [f32] {
        &buffers[self.buffers[value]][..self.lens[value]]
    }

    /// Works out all values. Those that the outputs name are there afterwards.
    fn run(&self, buffers: &mut [Vec<f32>], panel: &mut [[f32; BLOCK]]) {
        for (i, step) in self.steps.iter().enumerate() {
            // Out of the list, so that the others can be read meanwhile. This moves no number.
            let mut made = core::mem::take(&mut buffers[self.buffers[i + 1]]);
            let out = &mut made[..self.lens[i + 1]];
            let value = |value: usize| self.value(buffers, value);
            let is_in_place = |from: usize| self.buffers[from] == self.buffers[i + 1];
            match step {
                Step::Conv(from, conv) => conv.run(value(*from), out, panel),
                Step::Relu(from) if is_in_place(*from) => out.iter_mut().for_each(|v| *v = v.max(0.)),
                Step::Relu(from) => out.iter_mut().zip(value(*from)).for_each(|(out, v)| *out = v.max(0.)),
                Step::Scale(from, by) if is_in_place(*from) => out.iter_mut().for_each(|v| *v *= by),
                Step::Scale(from, by) => out.iter_mut().zip(value(*from)).for_each(|(out, v)| *out = v * by),
                Step::Add(a, b) => out.iter_mut().zip(value(*a)).zip(value(*b)).for_each(|((out, a), b)| *out = a + b),
                Step::Turn(from, channels) => for (c, plane) in value(*from).chunks_exact(out.len() / channels).enumerate() {
                    out[c..].iter_mut().step_by(*channels).zip(plane).for_each(|(out, v)| *out = *v);
                },
                Step::Join(parts) => {
                    let mut at = 0;
                    for part in parts {
                        let part = value(*part);
                        out[at..at + part.len()].copy_from_slice(part);
                        at += part.len();
                    }
                }
            }
            buffers[self.buffers[i + 1]] = made;
        }
    }
}

/// Works out what a node of the file does, and the shape of its result.
fn make<'a>(node: &mut Node<'a>, places: &Places<'a>, constants: &mut Constants<'a>) -> Result<Made, String> {
    let node_value = node.value.take();
    let node = &*node;
    let from = |i: usize| -> Result<(usize, &[usize]), String> {
        let name = node.from.get(i).ok_or("an input is missing")?;
        places.get(name).map(|(value, shape)| (*value, &shape[..])).ok_or_else(|| format!("{name:?} does not exist yet"))
    };
    Ok(match node.op {
        "Constant" => Made::Constant(node_value.ok_or("a constant without a value")?),
        // To 8 bits and back. The steps in between work with the numbers as they are.
        "QuantizeLinear" | "DequantizeLinear" => {
            let constant = |i: usize| node.from.get(i).and_then(|name| constants.get(name));
            let Some(value) = constant(0) else {
                let (value, shape) = from(0)?;
                return Ok(Made::Same(value, shape.to_vec()));
            };
            if node.op == "QuantizeLinear" {
                if value.floats.is_empty() {
                    return Err("whole numbers to be rounded".into());
                }
                return Ok(Made::Constant(value.clone()));
            }
            let [axis] = node.sizes("axis", [1])?;
            Made::Constant(value.dequantized(&constant(1).ok_or("no scale")?.floats, constant(2).map(|zero| &zero.ints[..]), axis)?)
        }
        "Conv" => {
            let (from, &[1, channels, height, width]) = from(0)? else { return Err("no picture to look at".into()) };
            let weights = node.from.get(1).and_then(|name| constants.remove(name)).ok_or("no weights")?;
            let [made, looks_at, down, across] = weights.dims[..] else { return Err("weights of a strange shape".into()) };
            let bias = match node.from.get(2) {
                Some(name) => constants.remove(name).ok_or("no bias")?.floats,
                None => vec![0.; made],
            };
            let [groups] = node.sizes("group", [1])?;
            if groups == 0 || groups.checked_mul(looks_at) != Some(channels) || made % groups != 0 || bias.len() != made || weights.floats.len() != size_of(&weights.dims)? {
                return Err("weights that do not fit the picture".into());
            }
            let ([sy, sx], [dy, dx], [top, left, bottom, right]) = (node.sizes("strides", [1; 2])?, node.sizes("dilations", [1; 2])?, node.sizes("pads", [0; 4])?);
            let (Some(down), Some(across)) = (Along::new(height, [down, sy, dy, top, bottom]), Along::new(width, [across, sx, dx, left, right])) else {
                return Err("a kernel larger than the picture".into());
            };
            let shape = vec![1, made, down.to, across.to];
            Made::By(Step::Conv(from, Conv::new(weights.floats, bias, [looks_at, made / groups], down, across)), shape)
        }
        "Relu" => {
            let (from, shape) = from(0)?;
            Made::By(Step::Relu(from), shape.to_vec())
        }
        "Mul" => {
            let ((from, shape), by) = from(0).map(|from| (from, 1)).or_else(|_| from(1).map(|from| (from, 0)))?;
            let Some([by]) = node.from.get(by).and_then(|name| constants.get(name)).map(|by| &by.floats[..]) else { return Err("a factor that is not one number".into()) };
            Made::By(Step::Scale(from, *by), shape.to_vec())
        }
        "Add" => {
            let ((a, shape), (b, other)) = (from(0)?, from(1)?);
            if shape != other {
                return Err("a sum of different shapes".into());
            }
            Made::By(Step::Add(a, b), shape.to_vec())
        }
        "Transpose" => {
            let (from, &[1, channels, height, width]) = from(0)? else { return Err("an order of no picture".into()) };
            if node.sizes("perm", [3, 2, 1, 0])? != [0, 2, 3, 1] {
                return Err("an order this does not know".into());
            }
            Made::By(Step::Turn(from, channels), vec![1, height, width, channels])
        }
        "Reshape" => {
            let (from, old) = from(0)?;
            let wanted = &node.from.get(1).and_then(|name| constants.get(name)).ok_or("no shape")?.ints;
            let has = size_of(old)?;
            let mut shape = wanted.iter().enumerate().map(|(i, dim)| match dim {
                0 => old.get(i).copied().ok_or("a size that is not there"),
                -1 => Ok(1),
                _ => usize::try_from(*dim).map_err(|_| "a size below nothing"),
            }).collect::<Result<Vec<_>, _>>()?;
            let known = size_of(&shape)?;
            match wanted.iter().filter(|dim| **dim == -1).count() {
                0 => {}
                1 => shape.iter_mut().zip(wanted).filter(|(_, dim)| **dim == -1).for_each(|(size, _)| *size = has / known),
                _ => return Err("a shape with two unknowns".into()),
            }
            if size_of(&shape)? != has {
                return Err("a shape of another size".into());
            }
            Made::Same(from, shape)
        }
        "Concat" => {
            let parts = (0..node.from.len()).map(from).collect::<Result<Vec<_>, _>>()?;
            let mut shape = parts.first().map(|(_, shape)| shape.to_vec()).ok_or("nothing to join")?;
            // With one picture only, joining along the second axis is putting one behind the other.
            let fits = |of: &[usize]| of.len() == shape.len() && of.len() > 1 && of[0] == 1 && of[2..] == shape[2..];
            if node.sizes("axis", [0])? != [1] || !parts.iter().all(|(_, part)| fits(part)) {
                return Err("parts that do not fit".into());
            }
            shape[1] = parts.iter().map(|(_, part)| part[1]).sum();
            Made::By(Step::Join(parts.iter().map(|(value, _)| *value).collect()), shape)
        }
        op => return Err(format!("{op:?} is an operator this does not know")),
    })
}

// ---- Faces ----

/// A face and how sure the network is. Its corners are shares of the picture, within it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FaceBox {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub score: f32,
}
const _: () = assert!(core::mem::size_of::<FaceBox>() <= 20 && !core::mem::needs_drop::<FaceBox>());

impl FaceBox {
    pub fn width(&self) -> f32 {
        (self.x2 - self.x1).max(0.)
    }

    pub fn height(&self) -> f32 {
        (self.y2 - self.y1).max(0.)
    }

    pub fn middle(&self) -> [f32; 2] {
        [(self.x1 + self.x2) / 2., (self.y1 + self.y2) / 2.]
    }

    pub fn size(&self) -> f32 {
        self.width() * self.height()
    }

    /// The share of both together that is common to them.
    pub fn overlap(&self, other: &Self) -> f32 {
        let common = Self { x1: self.x1.max(other.x1), y1: self.y1.max(other.y1), x2: self.x2.min(other.x2), y2: self.y2.min(other.y2), score: 0. }.size();
        common / (self.size() + other.size() - common).max(f32::EPSILON)
    }
}

/// Up to [`MAX_FACES`] faces, the surest first.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Faces {
    len: usize,
    faces: [FaceBox; MAX_FACES],
}

impl core::ops::Deref for Faces {
    type Target = [FaceBox];
    fn deref(&self) -> &[FaceBox] {
        &self.faces[..self.len]
    }
}

/// The first [`MAX_FACES`], for a finder of another kind.
impl FromIterator<FaceBox> for Faces {
    fn from_iter<I: IntoIterator<Item = FaceBox>>(faces: I) -> Self {
        let mut out = Self::default();
        for (to, face) in out.faces.iter_mut().zip(faces) {
            *to = face;
            out.len += 1;
        }
        out
    }
}

/// Where the network looks for faces: middle and size, in shares of the picture, in the order of its output.
fn cells() -> Vec<[f32; 4]> {
    let mut out = Vec::new();
    for (step, faces) in GRIDS {
        for y in 0..HEIGHT.div_ceil(step) {
            for x in 0..WIDTH.div_ceil(step) {
                let middle = |at: usize, side: usize| ((at as f32 + 0.5) * step as f32 / side as f32).min(1.);
                out.extend(faces.iter().map(|face| [middle(x, WIDTH), middle(y, HEIGHT), (face / WIDTH as f32).min(1.), (face / HEIGHT as f32).min(1.)]));
            }
        }
    }
    out
}

/// The face that the network's numbers for one cell mean, if it is sure of one.
fn face_at([x, y, w, h]: [f32; 4], [none, some]: [f32; 2], [dx, dy, dw, dh]: [f32; 4]) -> Option<FaceBox> {
    // Both are false for NaN.
    if !(some - none >= LEAST_MARGIN) {
        return None;
    }
    let score = 1. / (1. + exp_f32(none - some));
    if !(score >= LEAST_SCORE) {
        return None;
    }
    let (x, y) = (x + dx * CENTER_VARIANCE * w, y + dy * CENTER_VARIANCE * h);
    let (w, h) = (w * exp_f32(dw * SIZE_VARIANCE) / 2., h * exp_f32(dh * SIZE_VARIANCE) / 2.);
    let place = [x - w, y - h, x + w, y + h];
    let [x1, y1, x2, y2] = place.map(|v| v.clamp(0., 1.));
    let face = FaceBox { x1, y1, x2, y2, score };
    (place.iter().all(|v| v.is_finite()) && face.size() > 0.).then_some(face)
}

/// The surest of those that show the same face, the surest first.
fn thin_out(faces: &mut [FaceBox]) -> Faces {
    faces.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));
    let mut out = Faces::default();
    for face in faces {
        if out.len == MAX_FACES {
            break;
        }
        if out.iter().all(|kept| kept.overlap(face) <= MOST_OVERLAP) {
            out.faces[out.len] = *face;
            out.len += 1;
        }
    }
    out
}

// ---- Pictures ----

/// A share of the way between two pixels, in 1/128.
const BETWEEN: i32 = 128;

/// For each pixel of a side of the network's picture: the two of the input that it lies between, and how far it is to
/// the second.
fn between<const TO: usize>(from: usize) -> [(u32, u32, i32); TO] {
    core::array::from_fn(|at| {
        let at = ((at as f32 + 0.5) * from as f32 / TO as f32 - 0.5).clamp(0., (from - 1) as f32);
        (at as u32, (at as u32 + 1).min(from as u32 - 1), ((at - (at as u32) as f32) * BETWEEN as f32) as i32)
    })
}

/// Full-range BT.601, times 2^14: red from Cr, green from Cb and Cr, blue from Cb.
const RED_CR: i32 = 22970;
const GREEN: [i32; 2] = [-5638, -11700];
const BLUE_CB: i32 = 29032;

/// Stretches a picture to the network's size, as in its training, channels first. `colour` tells the colour between
/// two lines and two columns, times 2^14.
fn shrink(width: usize, height: usize, out: &mut [f32], colour: impl Fn((u32, u32, i32), (u32, u32, i32)) -> [i32; 3]) {
    let (columns, rows) = (between::<WIDTH>(width), between::<HEIGHT>(height));
    let (red, rest) = out.split_at_mut(PIXELS);
    let (green, blue) = rest.split_at_mut(PIXELS);
    let lines = red.chunks_exact_mut(WIDTH).zip(green.chunks_exact_mut(WIDTH)).zip(blue.chunks_exact_mut(WIDTH));
    for (row, ((red, green), blue)) in rows.iter().zip(lines) {
        for (((column, red), green), blue) in columns.iter().zip(red).zip(green).zip(blue) {
            [*red, *green, *blue] = colour(*row, *column).map(|c| (c as f32 * (1. / 16384.) - 127.) * (1. / 128.));
        }
    }
}

/// The value between four pixels, times 2^14.
fn mix((above, below, down): (u32, u32, i32), (left, right, across): (u32, u32, i32), pixel: impl Fn(u32, u32) -> u8) -> i32 {
    let line = |row: u32| {
        let (left, right) = (i32::from(pixel(row, left)), i32::from(pixel(row, right)));
        left * BETWEEN + (right - left) * across
    };
    let (above, below) = (line(above), line(below));
    above * BETWEEN + (below - above) * down
}

/// The most pixels of a side of a picture.
const MOST_SIDE: usize = 8192;

// ---- The detector ----

/// What one picture needs, made once by [`UltraFace::scratch`].
pub struct UltraFaceScratch {
    buffers: Vec<Vec<f32>>,
    panel: Vec<[f32; BLOCK]>,
    found: Vec<FaceBox>,
}

pub struct UltraFace {
    net: Net,
    cells: Vec<[f32; 4]>,
}

impl UltraFace {
    pub fn from_onnx(file: &[u8]) -> Result<Self, String> {
        let (net, cells) = (Net::read(file)?, cells());
        let shape = |i: usize| net.outputs.get(i).map(|(_, shape)| &shape[..]);
        if net.input_shape != [1, 3, HEIGHT, WIDTH] || net.outputs.len() != 2 || shape(0) != Some(&[1, cells.len(), 2]) || shape(1) != Some(&[1, cells.len(), 4]) {
            return Err("another network than the one that finds faces".into());
        }
        Ok(Self { net, cells })
    }

    /// The memory for the pictures. An error where there is not enough.
    pub fn scratch(&self) -> Result<UltraFaceScratch, String> {
        let (buffers, panel) = self.net.scratch()?;
        let mut found = Vec::new();
        found.try_reserve_exact(self.cells.len()).map_err(|_| "no memory for the faces")?;
        Ok(UltraFaceScratch { buffers, panel, found })
    }

    /// The faces in an RGB picture with packed rows. None in one that is not as long as it says.
    pub fn detect_rgb(&self, rgb: &[u8], width: usize, height: usize, scratch: &mut UltraFaceScratch) -> Faces {
        let sides = 1..=MOST_SIDE;
        if !sides.contains(&width) || !sides.contains(&height) || rgb.len() != width * height * 3 || !self.fits(scratch) {
            return Faces::default();
        }
        shrink(width, height, self.picture(scratch), |row, column| {
            core::array::from_fn(|c| mix(row, column, |y, x| rgb[(y as usize * width + x as usize) * 3 + c]))
        });
        self.find(scratch)
    }

    /// The same for full-range BT.601 NV12 of even sides, both planes with packed rows.
    pub fn detect_nv12(&self, y: &[u8], uv: &[u8], width: usize, height: usize, scratch: &mut UltraFaceScratch) -> Faces {
        let sides = 2..=MOST_SIDE;
        let is_even = width % 2 == 0 && height % 2 == 0;
        if !sides.contains(&width) || !sides.contains(&height) || !is_even || y.len() != width * height || uv.len() != width * height / 2 || !self.fits(scratch) {
            return Faces::default();
        }
        shrink(width, height, self.picture(scratch), |row, column| {
            let light = mix(row, column, |row, x| y[row as usize * width + x as usize]);
            // The colour of the pixel before: it is coarse anyway.
            let at = row.0 as usize / 2 * width + column.0 as usize / 2 * 2;
            let (cb, cr) = (i32::from(uv[at]) - 128, i32::from(uv[at + 1]) - 128);
            [light + RED_CR * cr, light + GREEN[0] * cb + GREEN[1] * cr, light + BLUE_CB * cb].map(|c| c.clamp(0, 255 << 14))
        });
        self.find(scratch)
    }

    /// Whether this network made the scratch memory, or one like it.
    fn fits(&self, scratch: &UltraFaceScratch) -> bool {
        scratch.buffers.iter().map(Vec::len).eq(self.net.buffer_lens.iter().copied()) && scratch.panel.len() == self.net.panel
    }

    fn picture<'a>(&self, scratch: &'a mut UltraFaceScratch) -> &'a mut [f32] {
        &mut scratch.buffers[self.net.buffers[0]][..3 * PIXELS]
    }

    fn find(&self, scratch: &mut UltraFaceScratch) -> Faces {
        let UltraFaceScratch { buffers, panel, found } = scratch;
        self.net.run(buffers, panel);
        let [scores, places] = [0, 1].map(|i| self.net.value(buffers, self.net.outputs[i].0));
        let numbers = scores.as_chunks::<2>().0.iter().zip(places.as_chunks::<4>().0);
        found.clear();
        found.extend(self.cells.iter().zip(numbers).filter_map(|(cell, (score, place))| face_at(*cell, *score, *place)));
        thin_out(found)
    }
}

#[cfg(test)]
#[path = "ultraface_tests.rs"]
pub(crate) mod tests;
