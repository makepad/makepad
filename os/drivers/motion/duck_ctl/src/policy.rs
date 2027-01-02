//! Feedforward policies, run straight from the bytes of their ONNX file.
//!
//! The reader follows the published ONNX protobuf schema (field numbers only) and takes one chain
//! of dense, elementwise and activation nodes from the one input to the one output. The weights
//! stay where they are in the file, in flash or in RAM: a compiled policy is a short list of slices.
//! The bytes are untrusted. Anything else in them is a [`PolicyError`], never a panic.

/// The widest layer, and the most layers, of a policy. The shipped ones have 512 and 9.
pub const MAX_WIDTH: usize = 512;
pub const MAX_LAYERS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyError {
    /// The bytes end early or break the wire format.
    Malformed(&'static str),
    /// Not exactly one input and one output.
    Interface,
    /// An operator, or a form of one, that is not supported.
    Unsupported(&'static str),
    /// A node reads a value or a tensor that nobody makes.
    Missing,
    /// The graph is not one chain from its input to its output.
    NotAChain,
    TooManyLayers,
    /// Two sizes that must agree do not, or one is above [`MAX_WIDTH`].
    Shape { expected: usize, got: usize },
    /// A weight, an observation or an action is NaN or infinite.
    NotFinite,
    /// The file says that it was trained for another robot: other joints, pose or observations.
    Trained(&'static str),
}

/// Little-endian `f32`s at any alignment.
type Floats<'a> = &'a [[u8; 4]];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arithmetic {
    Add,
    /// The chain minus the operand.
    Subtract,
    /// The operand minus the chain.
    SubtractFrom,
    Multiply,
    Divide,
}

#[derive(Clone, Copy, Debug)]
enum Layer<'a> {
    Dense {
        weights: Floats<'a>,
        /// Empty for none.
        bias: Floats<'a>,
        inputs: u16,
        outputs: u16,
        /// One row of weights for each output; otherwise one for each input.
        by_output: bool,
        /// Of the product, and of the bias.
        scale: [f32; 2],
    },
    /// With one value for all, or one for each.
    Elementwise(Arithmetic, Floats<'a>),
    Relu,
    Elu(f32),
    Tanh,
    /// `x * sigmoid(beta * x)`.
    Silu(f32),
}
const _: () = assert!(size_of::<Layer>() <= 56 && !core::mem::needs_drop::<Layer>());

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Activation {
    Relu,
    Elu,
    Tanh,
    Silu,
}

/// The two vectors that [`MlpPolicy::eval`] alternates between.
#[derive(Clone, Copy, Debug)]
pub struct Scratch([[f32; MAX_WIDTH]; 2]);

impl Default for Scratch {
    fn default() -> Self {
        Self([[0.0; MAX_WIDTH]; 2])
    }
}

/// A policy that is known to be whole, over the bytes it was read from.
#[derive(Clone, Copy, Debug)]
pub struct MlpPolicy<'a> {
    layers: [Layer<'a>; MAX_LAYERS],
    count: usize,
    inputs: usize,
    outputs: usize,
    /// The ONNX file, for its metadata; empty for flat weights.
    model: &'a [u8],
}

impl<'a> MlpPolicy<'a> {
    pub fn from_onnx(model: &'a [u8]) -> Result<Self, PolicyError> {
        let graph = Graph(last_message(model, 7)?.ok_or(PolicyError::Malformed("no graph"))?);
        let (input, output) = (graph.interface(11)?, graph.interface(12)?);
        let mut builder = Builder::new();
        let mut chain = input;
        // The output of a Sigmoid that still waits for its Mul: together they are a SiLU.
        let mut gate: Option<&[u8]> = None;
        let mut fields = Wire(graph.0);
        while let Some((number, field)) = fields.next()? {
            let (1, Field::Bytes(bytes)) = (number, field) else { continue };
            let node = Node::read(bytes)?;
            if node.op == b"Constant" {
                continue;
            }
            if let Some(gate) = gate.take() {
                let inputs = node.inputs();
                if node.op != b"Mul" || !(inputs == [chain, gate] || inputs == [gate, chain]) {
                    return Err(PolicyError::Unsupported("Sigmoid outside a SiLU"));
                }
                builder.push(Layer::Silu(1.0))?;
            } else {
                if node.inputs().iter().filter(|name| **name == chain).count() != 1 {
                    return Err(PolicyError::NotAChain);
                }
                if node.op == b"Sigmoid" {
                    node.takes(1..=1)?;
                    gate = Some(node.output);
                    continue;
                }
                builder.node(&node, &graph, chain)?;
            }
            chain = node.output;
        }
        if gate.is_some() || chain != output {
            return Err(PolicyError::NotAChain);
        }
        builder.finish(model)
    }

    /// A plain network from its weights alone, as little-endian `f32`s: for each layer of `sizes`
    /// one row of weights for each output, then the biases. The activation is between the layers.
    pub fn from_flat(bytes: &'a [u8], sizes: &[usize], activation: Activation) -> Result<Self, PolicyError> {
        let (mut rest, []) = bytes.as_chunks::<4>() else { return Err(PolicyError::Malformed("a cut float")) };
        let mut builder = Builder::new();
        for pair in sizes.windows(2) {
            let &[inputs, outputs] = pair else { break };
            if builder.count > 0 {
                builder.push(match activation {
                    Activation::Relu => Layer::Relu,
                    Activation::Elu => Layer::Elu(1.0),
                    Activation::Tanh => Layer::Tanh,
                    Activation::Silu => Layer::Silu(1.0),
                })?;
            }
            let short = PolicyError::Malformed("too few weights");
            let (weights, after) = inputs.checked_mul(outputs).and_then(|len| rest.split_at_checked(len)).ok_or(short)?;
            let (bias, after) = after.split_at_checked(outputs).ok_or(short)?;
            builder.dense(weights, bias, [inputs, outputs], true, [1.0; 2])?;
            rest = after;
        }
        if !rest.is_empty() {
            return Err(PolicyError::Malformed("too many weights"));
        }
        builder.finish(&[])
    }

    pub fn inputs(&self) -> usize {
        self.inputs
    }

    pub fn outputs(&self) -> usize {
        self.outputs
    }

    /// What the file says under `key` in its `metadata_props`; empty if nothing. A key given twice is
    /// refused: one entry could hide what the other says.
    pub fn metadata(&self, key: &str) -> Result<&'a str, PolicyError> {
        let mut fields = Wire(self.model);
        let mut found = None;
        while let Some((number, field)) = fields.next()? {
            let (14, Field::Bytes(entry)) = (number, field) else { continue };
            if last_message(entry, 1)? == Some(key.as_bytes()) {
                if found.replace(last_message(entry, 2)?.unwrap_or_default()).is_some() {
                    return Err(PolicyError::Malformed("metadata given twice"));
                }
            }
        }
        core::str::from_utf8(found.unwrap_or_default()).map(str::trim).map_err(|_| PolicyError::Malformed("metadata is not text"))
    }

    /// Runs the policy. On an error `out` holds no usable action.
    #[cfg_attr(any(relax, relax_standalone), relax(hot))]
    pub fn eval(&self, observation: &[f32], out: &mut [f32], scratch: &mut Scratch) -> Result<(), PolicyError> {
        for (expected, got) in [(self.inputs, observation.len()), (self.outputs, out.len())] {
            if expected != got {
                return Err(PolicyError::Shape { expected, got });
            }
        }
        if !observation.iter().all(|v| v.is_finite()) {
            return Err(PolicyError::NotFinite);
        }
        let [current, next] = &mut scratch.0;
        let (mut current, mut next) = (current, next);
        let mut width = self.inputs;
        current[..width].copy_from_slice(observation);
        for layer in &self.layers[..self.count] {
            let values = &mut current[..width];
            match *layer {
                Layer::Dense { weights, bias, inputs, outputs, by_output, scale } => {
                    let (inputs, outputs) = (usize::from(inputs), usize::from(outputs));
                    let made = &mut next[..outputs];
                    if by_output {
                        for (out, row) in made.iter_mut().zip(weights.chunks_exact(inputs)) {
                            *out = dot(row, values);
                        }
                    } else {
                        made.fill(0.0);
                        for (value, row) in values.iter().zip(weights.chunks_exact(outputs)) {
                            for (out, weight) in made.iter_mut().zip(row) {
                                *out += value * f32::from_le_bytes(*weight);
                            }
                        }
                    }
                    if scale[0] != 1.0 {
                        made.iter_mut().for_each(|out| *out *= scale[0]);
                    }
                    for (out, bias) in made.iter_mut().zip(bias) {
                        *out += scale[1] * f32::from_le_bytes(*bias);
                    }
                    core::mem::swap(&mut current, &mut next);
                    width = outputs;
                }
                Layer::Elementwise(how, by) => match how {
                    Arithmetic::Add => zip_with(values, by, |v, by| v + by),
                    Arithmetic::Subtract => zip_with(values, by, |v, by| v - by),
                    Arithmetic::SubtractFrom => zip_with(values, by, |v, by| by - v),
                    Arithmetic::Multiply => zip_with(values, by, |v, by| v * by),
                    Arithmetic::Divide => zip_with(values, by, |v, by| v / by),
                },
                Layer::Relu => values.iter_mut().for_each(|v| *v = if *v < 0.0 { 0.0 } else { *v }),
                Layer::Elu(alpha) => values.iter_mut().for_each(|v| *v = if *v < 0.0 { alpha * (exp(*v) - 1.0) } else { *v }),
                Layer::Tanh => values.iter_mut().for_each(|v| *v = tanh(*v)),
                Layer::Silu(beta) => values.iter_mut().for_each(|v| *v = silu(beta, *v)),
            }
            // After every layer: an activation makes a finite number of an infinite one.
            if !current[..width].iter().fold(true, |finite, v| finite & v.is_finite()) {
                return Err(PolicyError::NotFinite);
            }
        }
        out.copy_from_slice(&current[..width]);
        Ok(())
    }
}

/// `dot(a, b)` in sixteen lanes, so that the additions do not wait for each other.
#[inline]
fn dot(a: Floats, b: &[f32]) -> f32 {
    const LANES: usize = 16;
    let (a_blocks, a_tail) = a.as_chunks::<LANES>();
    let (b_blocks, b_tail) = b.as_chunks::<LANES>();
    let mut sums = [0.0f32; LANES];
    for (a, b) in a_blocks.iter().zip(b_blocks) {
        for lane in 0..LANES {
            sums[lane] += f32::from_le_bytes(a[lane]) * b[lane];
        }
    }
    let tail: f32 = a_tail.iter().zip(b_tail).map(|(a, b)| f32::from_le_bytes(*a) * b).sum();
    // Pairwise, so that the rounding stays small.
    let quarter = |at: usize| (sums[at] + sums[at + 1]) + (sums[at + 2] + sums[at + 3]);
    (quarter(0) + quarter(4)) + (quarter(8) + quarter(12)) + tail
}

#[inline]
fn zip_with(values: &mut [f32], by: Floats, f: impl Fn(f32, f32) -> f32) {
    if let [one] = by {
        let one = f32::from_le_bytes(*one);
        values.iter_mut().for_each(|v| *v = f(*v, one));
    } else {
        values.iter_mut().zip(by).for_each(|(v, by)| *v = f(*v, f32::from_le_bytes(*by)));
    }
}

/// `e^x` to a few units in the last place, for `x` in -87 to 88 and held at the ends beyond.
#[inline]
pub(crate) fn exp(x: f32) -> f32 {
    let x = x.clamp(-87.0, 88.0);
    let turns = x * core::f32::consts::LOG2_E;
    let n = (turns + if turns < 0.0 { -0.5 } else { 0.5 }) as i32;
    // ln 2 in two parts: the first times `n` is exact.
    let r = x - n as f32 * 0.693_359_4 + n as f32 * 2.121_944_4e-4;
    let series = 1.0 + r * (1.0 + r * (0.5 + r * (1.0 / 6.0 + r * (1.0 / 24.0 + r * (1.0 / 120.0 + r / 720.0)))));
    series * f32::from_bits(((n + 127) as u32) << 23)
}

/// `x * sigmoid(beta * x)`. Far below zero that is zero, where `exp` is held at its end.
#[inline]
pub(crate) fn silu(beta: f32, x: f32) -> f32 {
    let scaled = beta * x;
    if scaled < -87.0 { 0.0 } else { x / (1.0 + exp(-scaled)) }
}

#[inline]
pub(crate) fn tanh(x: f32) -> f32 {
    let t = exp(-2.0 * x.abs());
    ((1.0 - t) / (1.0 + t)).copysign(x)
}

/// Sine and cosine of a finite angle of a few turns at most, given in turns.
pub(crate) fn sin_cos_turns(turns: f32) -> (f32, f32) {
    let quarters = f64::from(turns) * 4.0;
    let n = (quarters + if quarters < 0.0 { -0.5 } else { 0.5 }) as i32;
    let r = (quarters - f64::from(n)) * core::f64::consts::FRAC_PI_2;
    let s = r * r;
    let sine = r * (1.0 - s / 6.0 * (1.0 - s / 20.0 * (1.0 - s / 42.0 * (1.0 - s / 72.0))));
    let cosine = 1.0 - s / 2.0 * (1.0 - s / 12.0 * (1.0 - s / 30.0 * (1.0 - s / 56.0)));
    let (sine, cosine) = (sine as f32, cosine as f32);
    match n & 3 {
        0 => (sine, cosine),
        1 => (cosine, -sine),
        2 => (-sine, -cosine),
        _ => (-cosine, sine),
    }
}

// ---- Building ----

struct Builder<'a> {
    layers: [Layer<'a>; MAX_LAYERS],
    count: usize,
    inputs: Option<usize>,
    /// How wide the chain is now. Unknown until the first tensor that is not a single value.
    width: Option<usize>,
}

impl<'a> Builder<'a> {
    fn new() -> Self {
        Self { layers: [Layer::Relu; MAX_LAYERS], count: 0, inputs: None, width: None }
    }

    fn push(&mut self, layer: Layer<'a>) -> Result<(), PolicyError> {
        *self.layers.get_mut(self.count).ok_or(PolicyError::TooManyLayers)? = layer;
        self.count += 1;
        Ok(())
    }

    fn set_width(&mut self, got: usize) -> Result<(), PolicyError> {
        if got == 0 || got > MAX_WIDTH {
            return Err(PolicyError::Shape { expected: MAX_WIDTH, got });
        }
        self.inputs.get_or_insert(got);
        match *self.width.get_or_insert(got) {
            expected if expected != got => Err(PolicyError::Shape { expected, got }),
            _ => Ok(()),
        }
    }

    fn dense(&mut self, weights: Floats<'a>, bias: Floats<'a>, [inputs, outputs]: [usize; 2], by_output: bool, scale: [f32; 2]) -> Result<(), PolicyError> {
        self.set_width(inputs)?;
        self.width = None;
        self.set_width(outputs)?;
        if !bias.is_empty() && bias.len() != outputs {
            return Err(PolicyError::Shape { expected: outputs, got: bias.len() });
        }
        if !all_finite(weights) || !all_finite(bias) || !scale.iter().all(|v| v.is_finite()) {
            return Err(PolicyError::NotFinite);
        }
        // Both are at most MAX_WIDTH.
        self.push(Layer::Dense { weights, bias, inputs: inputs as u16, outputs: outputs as u16, by_output, scale })
    }

    fn node(&mut self, node: &Node<'a>, graph: &Graph<'a>, chain: &[u8]) -> Result<(), PolicyError> {
        match node.op {
            b"Gemm" => {
                node.takes(2..=3)?;
                if node.inputs[0] != chain || node.trans_a {
                    return Err(PolicyError::Unsupported("Gemm whose A is not the observation"));
                }
                let weights = graph.tensor(node.inputs[1])?;
                let bias = if node.count == 3 { graph.tensor(node.inputs[2])?.vector()? } else { &[] };
                self.matrix(weights, bias, node.trans_b, [node.alpha.unwrap_or(1.0), node.beta.unwrap_or(1.0)])
            }
            b"MatMul" => {
                node.takes(2..=2)?;
                if node.inputs[0] != chain {
                    return Err(PolicyError::Unsupported("MatMul with its weights on the left"));
                }
                self.matrix(graph.tensor(node.inputs[1])?, &[], false, [1.0; 2])
            }
            b"Add" | b"Sub" | b"Mul" | b"Div" => {
                node.takes(2..=2)?;
                let chain_first = node.inputs[0] == chain;
                let by = graph.tensor(node.inputs[usize::from(chain_first)])?.vector()?;
                let how = match (node.op, chain_first) {
                    (b"Add", _) => Arithmetic::Add,
                    (b"Sub", true) => Arithmetic::Subtract,
                    (b"Sub", false) => Arithmetic::SubtractFrom,
                    (b"Mul", _) => Arithmetic::Multiply,
                    (_, true) => Arithmetic::Divide,
                    (_, false) => return Err(PolicyError::Unsupported("Div by the observation")),
                };
                if by.len() != 1 {
                    self.set_width(by.len())?;
                }
                let usable = |v: f32| v.is_finite() && (how != Arithmetic::Divide || (1.0 / v).is_finite());
                if !by.iter().all(|v| usable(f32::from_le_bytes(*v))) {
                    return Err(PolicyError::NotFinite);
                }
                self.push(Layer::Elementwise(how, by))
            }
            b"Relu" | b"Elu" | b"Tanh" | b"Swish" | b"Silu" | b"Identity" => {
                node.takes(1..=1)?;
                let alpha = node.alpha.unwrap_or(1.0);
                if !alpha.is_finite() {
                    return Err(PolicyError::NotFinite);
                }
                match node.op {
                    b"Relu" => self.push(Layer::Relu),
                    b"Elu" => self.push(Layer::Elu(alpha)),
                    b"Tanh" => self.push(Layer::Tanh),
                    b"Identity" => Ok(()),
                    _ => self.push(Layer::Silu(alpha)),
                }
            }
            _ => Err(PolicyError::Unsupported("operator")),
        }
    }

    fn matrix(&mut self, weights: Tensor<'a>, bias: Floats<'a>, by_output: bool, scale: [f32; 2]) -> Result<(), PolicyError> {
        let (2, [rows, columns]) = (weights.rank, weights.dims) else { return Err(PolicyError::Unsupported("weights that are no matrix")) };
        self.dense(weights.values, bias, if by_output { [columns, rows] } else { [rows, columns] }, by_output, scale)
    }

    fn finish(self, model: &'a [u8]) -> Result<MlpPolicy<'a>, PolicyError> {
        let (Some(inputs), Some(outputs)) = (self.inputs, self.width) else { return Err(PolicyError::Missing) };
        Ok(MlpPolicy { layers: self.layers, count: self.count, inputs, outputs, model })
    }
}

fn all_finite(values: Floats) -> bool {
    values.iter().all(|v| f32::from_le_bytes(*v).is_finite())
}

// ---- The file ----

/// A protobuf message, read from its front.
struct Wire<'a>(&'a [u8]);

#[derive(Clone, Copy)]
enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed32([u8; 4]),
    /// Nothing that a policy needs.
    Fixed64,
}

impl<'a> Wire<'a> {
    fn varint(&mut self) -> Result<u64, PolicyError> {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = self.0.split_first().ok_or(PolicyError::Malformed("a cut varint"))?;
            self.0 = rest;
            if shift == 63 && byte > 1 {
                return Err(PolicyError::Malformed("a varint above 64 bits"));
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        // The tenth byte ends it or is refused.
        Err(PolicyError::Malformed("a varint above 64 bits"))
    }

    fn take(&mut self, len: u64) -> Result<&'a [u8], PolicyError> {
        let (taken, rest) = usize::try_from(len).ok().and_then(|len| self.0.split_at_checked(len)).ok_or(PolicyError::Malformed("a cut field"))?;
        self.0 = rest;
        Ok(taken)
    }

    /// The next field and its number, or `None` at the end.
    fn next(&mut self) -> Result<Option<(u64, Field<'a>)>, PolicyError> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let key = self.varint()?;
        let field = match key & 7 {
            0 => Field::Varint(self.varint()?),
            1 => self.take(8).map(|_| Field::Fixed64)?,
            2 => {
                let len = self.varint()?;
                Field::Bytes(self.take(len)?)
            }
            5 => {
                let (value, rest) = self.0.split_first_chunk().ok_or(PolicyError::Malformed("a cut field"))?;
                self.0 = rest;
                Field::Fixed32(*value)
            }
            _ => return Err(PolicyError::Malformed("an unknown wire type")),
        };
        Ok(Some((key >> 3, field)))
    }
}

/// The last field `wanted` of a message, if it is a string or a message.
fn last_message(bytes: &[u8], wanted: u64) -> Result<Option<&[u8]>, PolicyError> {
    let (mut fields, mut last) = (Wire(bytes), None);
    while let Some((number, field)) = fields.next()? {
        if let (true, Field::Bytes(bytes)) = (number == wanted, field) {
            last = Some(bytes);
        }
    }
    Ok(last)
}

struct Node<'a> {
    inputs: [&'a [u8]; 3],
    count: usize,
    output: &'a [u8],
    op: &'a [u8],
    alpha: Option<f32>,
    beta: Option<f32>,
    trans_a: bool,
    trans_b: bool,
    /// Of a Constant.
    value: Option<&'a [u8]>,
}

impl<'a> Node<'a> {
    fn read(bytes: &'a [u8]) -> Result<Self, PolicyError> {
        let mut node = Self { inputs: [&[]; 3], count: 0, output: &[], op: &[], alpha: None, beta: None, trans_a: false, trans_b: false, value: None };
        let mut outputs = 0;
        let mut fields = Wire(bytes);
        while let Some((number, field)) = fields.next()? {
            let Field::Bytes(bytes) = field else { continue };
            match number {
                1 => {
                    *node.inputs.get_mut(node.count).ok_or(PolicyError::Unsupported("more than three inputs"))? = bytes;
                    node.count += 1;
                }
                2 => (node.output, outputs) = (bytes, outputs + 1),
                4 => node.op = bytes,
                5 => node.attribute(bytes)?,
                7 if !bytes.is_empty() && bytes != b"ai.onnx" => return Err(PolicyError::Unsupported("an operator of another domain")),
                _ => {}
            }
        }
        // Optional inputs at the end may be written as empty names.
        while node.count > 0 && node.inputs[node.count - 1].is_empty() {
            node.count -= 1;
        }
        if outputs == 1 { Ok(node) } else { Err(PolicyError::NotAChain) }
    }

    fn attribute(&mut self, bytes: &'a [u8]) -> Result<(), PolicyError> {
        let (mut name, mut float, mut int, mut tensor) = (&[][..], None, 0, None);
        let mut fields = Wire(bytes);
        while let Some((number, field)) = fields.next()? {
            match (number, field) {
                (1, Field::Bytes(bytes)) => name = bytes,
                (2, Field::Fixed32(value)) => float = Some(f32::from_le_bytes(value)),
                (3, Field::Varint(value)) => int = value,
                (5, Field::Bytes(bytes)) => tensor = Some(bytes),
                _ => {}
            }
        }
        match name {
            b"alpha" => self.alpha = float,
            b"beta" => self.beta = float,
            b"transA" => self.trans_a = int != 0,
            b"transB" => self.trans_b = int != 0,
            b"value" => self.value = tensor,
            _ => {}
        }
        Ok(())
    }

    fn inputs(&self) -> &[&'a [u8]] {
        &self.inputs[..self.count]
    }

    fn takes(&self, inputs: core::ops::RangeInclusive<usize>) -> Result<(), PolicyError> {
        if inputs.contains(&self.count) { Ok(()) } else { Err(PolicyError::Unsupported("another number of inputs")) }
    }
}

struct Tensor<'a> {
    values: Floats<'a>,
    /// The last two; a missing one is 1.
    dims: [usize; 2],
    rank: usize,
}

impl<'a> Tensor<'a> {
    fn read(bytes: &'a [u8]) -> Result<Self, PolicyError> {
        let mut out = Self { values: &[], dims: [1; 2], rank: 0 };
        let (mut data_type, mut data) = (0, None);
        let mut fields = Wire(bytes);
        while let Some((number, field)) = fields.next()? {
            match (number, field) {
                (1, Field::Varint(size)) => out.dimension(size)?,
                (1, Field::Bytes(packed)) => {
                    let mut sizes = Wire(packed);
                    while !sizes.0.is_empty() {
                        out.dimension(sizes.varint()?)?;
                    }
                }
                (2, Field::Varint(value)) => data_type = value,
                (4 | 9, Field::Bytes(bytes)) if data.is_none() => data = Some(bytes),
                (4 | 9, _) => return Err(PolicyError::Unsupported("floats in pieces")),
                (13, _) => return Err(PolicyError::Unsupported("weights in another file")),
                (14, Field::Varint(place)) if place != 0 => return Err(PolicyError::Unsupported("weights in another file")),
                _ => {}
            }
        }
        const FLOAT: u64 = 1;
        if data_type != FLOAT {
            return Err(PolicyError::Unsupported("a tensor that is not float32"));
        }
        let (values, []) = data.unwrap_or_default().as_chunks::<4>() else { return Err(PolicyError::Malformed("a cut float")) };
        out.values = values;
        let [rows, columns] = out.dims;
        let expected = rows.checked_mul(columns).ok_or(PolicyError::Malformed("dimensions overflow"))?;
        if expected != values.len() || expected == 0 {
            return Err(PolicyError::Shape { expected, got: values.len() });
        }
        Ok(out)
    }

    fn dimension(&mut self, size: u64) -> Result<(), PolicyError> {
        if self.rank == 2 {
            return Err(PolicyError::Unsupported("a tensor of more than two dimensions"));
        }
        self.dims = [self.dims[1], usize::try_from(size).map_err(|_| PolicyError::Malformed("dimensions overflow"))?];
        self.rank += 1;
        Ok(())
    }

    /// The values, if they are not the rows of a matrix.
    fn vector(self) -> Result<Floats<'a>, PolicyError> {
        if self.dims[0] == 1 { Ok(self.values) } else { Err(PolicyError::Unsupported("a matrix where a vector belongs")) }
    }
}

struct Graph<'a>(&'a [u8]);

impl<'a> Graph<'a> {
    /// The one input (field 11) or output (12). Old exporters list the weights as inputs too.
    fn interface(&self, wanted: u64) -> Result<&'a [u8], PolicyError> {
        let (mut fields, mut found) = (Wire(self.0), None);
        while let Some((number, field)) = fields.next()? {
            let (true, Field::Bytes(bytes)) = (number == wanted, field) else { continue };
            let name = last_message(bytes, 1)?.ok_or(PolicyError::Interface)?;
            if self.find(name)?.is_none() && found.replace(name).is_some() {
                return Err(PolicyError::Interface);
            }
        }
        found.ok_or(PolicyError::Interface)
    }

    /// The bytes of a tensor: an initializer, or the value of a Constant.
    fn find(&self, name: &[u8]) -> Result<Option<&'a [u8]>, PolicyError> {
        let mut fields = Wire(self.0);
        while let Some((number, field)) = fields.next()? {
            match (number, field) {
                (5, Field::Bytes(tensor)) if last_message(tensor, 8)? == Some(name) => return Ok(Some(tensor)),
                (1, Field::Bytes(node)) => {
                    let node = Node::read(node)?;
                    if node.op == b"Constant" && node.output == name {
                        return node.value.map(Some).ok_or(PolicyError::Unsupported("a Constant without a tensor"));
                    }
                }
                _ => {}
            }
        }
        Ok(None)
    }

    fn tensor(&self, name: &[u8]) -> Result<Tensor<'a>, PolicyError> {
        Tensor::read(self.find(name)?.ok_or(PolicyError::Missing)?)
    }
}
