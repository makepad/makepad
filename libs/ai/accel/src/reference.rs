//! Scalar oracle for dense logical f32 tensors. No implicit layout conversion,
//! precision demotion or enlargement to a covering shape bucket.
use crate::{memory::elements, AccelError, AccelResult, Attention, CancelToken, ConvAxis,
    NeuralGraph, Op, PrecisionPolicy, StorageEncoding, TensorSpec, UnsupportedReason, Weights};
use alloc::{sync::Arc, vec, vec::Vec};
use libm::{expf, sqrtf, tanhf};

#[derive(Clone, Debug)]
pub struct Tensor {
    pub shape: Vec<usize>,
    pub data: Arc<[f32]>,
}

impl Tensor {
    pub fn new(shape: impl Into<Vec<usize>>, data: impl Into<Arc<[f32]>>) -> AccelResult<Self> {
        let tensor = Self { shape: shape.into(), data: data.into() };
        if elements(&tensor.shape)? != tensor.data.len() { return Err(AccelError::InvalidShape) }
        Ok(tensor)
    }

    pub fn close_to(&self, reference: &Self, atol: f32, rtol: f32) -> bool {
        self.shape == reference.shape && self.data.len() == reference.data.len() &&
            self.data.iter().zip(reference.data.iter()).all(|(&x, &y)| close(x, y, atol, rtol))
    }
}

pub fn close(actual: f32, expected: f32, atol: f32, rtol: f32) -> bool {
    actual.is_finite() && expected.is_finite() && atol.is_finite() && rtol.is_finite() &&
        atol >= 0.0 && rtol >= 0.0 &&
        (actual as f64 - expected as f64).abs() <= atol as f64 + rtol as f64 * (expected as f64).abs()
}

pub struct ReferenceExecutor {
    graph: NeuralGraph,
    specs: Vec<TensorSpec>,
    weights: Vec<Arc<[f32]>>,
    states: Vec<Arc<[f32]>>,
}

impl ReferenceExecutor {
    pub fn new(graph: NeuralGraph, weights: Weights) -> AccelResult<Self> {
        let specs = graph.infer()?;
        weights.validate(&graph.weights)?;
        if graph.precision != PrecisionPolicy::default() {
            return Err(AccelError::Unsupported(UnsupportedReason::Precision));
        }
        for spec in specs.iter().chain(&graph.states) {
            if spec.encoding != StorageEncoding::F32 {
                return Err(AccelError::Unsupported(UnsupportedReason::Precision));
            }
            if *spec != TensorSpec::dense(spec.shape.clone(), spec.encoding)? {
                return Err(AccelError::Unsupported(UnsupportedReason::Layout));
            }
            if spec.required_bytes()? > isize::MAX as usize { return Err(AccelError::Overflow) }
        }
        let weights = weights.blobs().iter().map(|bytes| {
            bytes.as_chunks::<4>().0.iter().copied().map(f32::from_le_bytes).collect()
        }).collect();
        let states = graph.states.iter().map(|s| Ok(vec![0.; elements(&s.shape)?].into()))
            .collect::<AccelResult<_>>()?;
        Ok(Self { graph, specs, weights, states })
    }

    pub fn reset(&mut self) {
        for state in &mut self.states { Arc::make_mut(state).fill(0.0) }
    }

    pub fn run(&mut self, inputs: &[Tensor], cancel: &CancelToken) -> AccelResult<Vec<Tensor>> {
        cancel.check()?;
        if inputs.len() != self.graph.inputs.len() { return Err(AccelError::InvalidShape) }
        let mut values = Vec::with_capacity(self.specs.len());
        for (tensor, spec) in inputs.iter().zip(&self.graph.inputs) {
            if tensor.shape != spec.shape || tensor.data.len() != elements(&spec.shape)? {
                return Err(AccelError::InvalidShape);
            }
            values.push(tensor.data.clone());
        }
        values.extend(self.weights.iter().cloned());
        let mut next = self.states.clone();
        for node in &self.graph.nodes {
            cancel.check()?;
            let result = match node.op {
                Op::StateRead(slot) => self.states[slot].clone(),
                Op::StateWrite(slot) => {
                    let value = values[node.inputs[0].0].clone();
                    next[slot] = value.clone();
                    value
                }
                Op::Reshape(_) | Op::Cast(_) => values[node.inputs[0].0].clone(),
                _ => {
                    let args: Vec<_> = node.inputs.iter().map(|v| Operand {
                        dims: &self.specs[v.0].shape, data: &values[v.0],
                    }).collect();
                    execute(&node.op, &args, &self.specs[values.len()].shape, cancel)?.into()
                }
            };
            values.push(result);
        }
        let outputs = self.graph.outputs.iter().map(|v| Tensor {
            shape: self.specs[v.0].shape.clone(), data: values[v.0].clone(),
        }).collect();
        cancel.check()?;
        self.states = next;
        Ok(outputs)
    }
}

#[derive(Clone, Copy)]
struct Operand<'a> {
    dims: &'a [usize],
    data: &'a [f32],
}

fn execute(op: &Op, args: &[Operand<'_>], shape: &[usize], cancel: &CancelToken) -> AccelResult<Vec<f32>> {
    use Op::*;
    let x = args[0].data;
    let width = *shape.last().unwrap();
    let mut out = vec![0.0; elements(shape)?];
    match op {
        MatMul | Conv1x1 => {
            let k = *args[0].dims.last().unwrap();
            let weights = args[1].data;
            for (row, dst) in x.chunks_exact(k).zip(out.chunks_exact_mut(width)) {
                cancel.check()?;
                for (j, y) in dst.iter_mut().enumerate() {
                    let mut sum = 0.0;
                    for (i, &v) in row.iter().enumerate() {
                        let at = if matches!(op, MatMul) { i * width + j } else { j * k + i };
                        sum += v * weights[at];
                    }
                    *y = sum + args.get(2).map_or(0.0, |b| b.data[j]);
                }
            }
        }
        Conv1d { axis, groups } => {
            conv(args, shape, [ConvAxis::default(), *axis], *groups, &mut out, cancel)?;
        }
        Conv2d { axes, groups } => conv(args, shape, *axes, *groups, &mut out, cancel)?,
        LayerNorm { epsilon } | RmsNorm { epsilon } => {
            for (row, dst) in x.chunks_exact(width).zip(out.chunks_exact_mut(width)) {
                cancel.check()?;
                let mean = if matches!(op, LayerNorm { .. }) {
                    row.iter().sum::<f32>() / width as f32
                } else { 0.0 };
                let var = row.iter().map(|&v| (v - mean) * (v - mean)).sum::<f32>() / width as f32;
                let scale = 1.0 / sqrtf(var + epsilon);
                for (j, y) in dst.iter_mut().enumerate() {
                    *y = (row[j] - mean) * scale * args.get(1).map_or(1.0, |g| g.data[j])
                        + args.get(2).map_or(0.0, |b| b.data[j]);
                }
            }
        }
        Softmax => {
            out.copy_from_slice(x);
            for row in out.chunks_exact_mut(width) {
                cancel.check()?;
                softmax(row);
            }
        }
        Attention(mask) => attention(args, *mask, &mut out, cancel)?,
        Transpose(axes) => {
            for (i, y) in out.iter_mut().enumerate() {
                let mut src = 0;
                let mut index = i;
                for (&axis, &n) in axes.iter().zip(shape).rev() {
                    let stride: usize = args[0].dims[axis + 1..].iter().product();
                    src += (index % n) * stride;
                    index /= n;
                }
                *y = x[src];
            }
        }
        Slice { axis, start, .. } => {
            let stride: usize = shape[axis + 1..].iter().product();
            let step = stride * args[0].dims[*axis];
            for (src, dst) in x.chunks_exact(step).zip(out.chunks_exact_mut(stride * shape[*axis])) {
                dst.copy_from_slice(&src[start * stride..start * stride + dst.len()]);
            }
        }
        Concat { axis } => {
            let stride: usize = shape[axis + 1..].iter().product();
            for (i, row) in out.chunks_exact_mut(stride * shape[*axis]).enumerate() {
                let mut offset = 0;
                for arg in args {
                    let n = arg.dims[*axis] * stride;
                    row[offset..offset + n].copy_from_slice(&arg.data[i * n..(i + 1) * n]);
                    offset += n;
                }
            }
        }
        Add | Mul | Sub | BiasAdd | Gelu | Silu | Relu | Sigmoid | Tanh => {
            for (i, (&v, y)) in x.iter().zip(&mut out).enumerate() {
                *y = match op {
                    Add => v + args[1].data[i],
                    Mul => v * args[1].data[i],
                    Sub => v - args[1].data[i],
                    BiasAdd => v + args[1].data[i % width],
                    // The tanh approximation used by the speech encoder.
                    Gelu => 0.5 * v * (1.0 + tanhf(0.797_884_6 * (v + 0.044715 * v * v * v))),
                    Silu => v / (1.0 + expf(-v)),
                    Relu => v.max(0.0),
                    Sigmoid => 1.0 / (1.0 + expf(-v)),
                    Tanh => tanhf(v),
                    _ => unreachable!(),
                }
            }
        }
        StateRead(_) | StateWrite(_) | Reshape(_) | Cast(_) => unreachable!(),
    }
    Ok(out)
}

fn conv(args: &[Operand<'_>], shape: &[usize], axes: [ConvAxis; 2], groups: usize,
    out: &mut [f32], cancel: &CancelToken) -> AccelResult<()> {
    // Lift a 1D convolution to a single row. The validated window bounds
    // prove the coordinate products and all dense indices fit.
    let hw = |dims: &[usize]| match dims {
        [_, w, _] => (1, *w),
        [_, h, w, _] => (*h, *w),
        _ => unreachable!(),
    };
    let (ih, iw) = hw(args[0].dims);
    let (kh, kw) = hw(args[1].dims);
    let (oh, ow) = hw(shape);
    let ic = *args[0].dims.last().unwrap();
    let oc = *shape.last().unwrap();
    let channels = ic / groups;
    let [ay, ax] = axes;
    for (i, dst) in out.chunks_exact_mut(oc).enumerate() {
        cancel.check()?;
        let (batch, y, x) = (i / (oh * ow), i / ow % oh, i % ow);
        for (o, value) in dst.iter_mut().enumerate() {
            let start = o / (oc / groups) * channels;
            let mut sum = 0.0;
            for dy in 0..kh {
                let Some(row) = (y * ay.stride + dy * ay.dilation).checked_sub(ay.pad_before) else { continue };
                if row >= ih { continue }
                for dx in 0..kw {
                    let Some(col) = (x * ax.stride + dx * ax.dilation).checked_sub(ax.pad_before) else { continue };
                    if col >= iw { continue }
                    let src = ((batch * ih + row) * iw + col) * ic + start;
                    let weight = ((o * kh + dy) * kw + dx) * channels;
                    for c in 0..channels {
                        sum += args[0].data[src + c] * args[1].data[weight + c];
                    }
                }
            }
            *value = sum + args.get(2).map_or(0.0, |b| b.data[o]);
        }
    }
    Ok(())
}

fn softmax(row: &mut [f32]) {
    let max = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    if max == f32::NEG_INFINITY {
        row.fill(0.0);
        return;
    }
    let mut sum = 0.0;
    for v in row.iter_mut() {
        *v = expf(*v - max);
        sum += *v;
    }
    for v in row { *v /= sum }
}

fn attention(args: &[Operand<'_>], mask: Attention, out: &mut [f32], cancel: &CancelToken)
    -> AccelResult<()> {
    let [batch, queries, width] = args[0].dims[..] else { unreachable!() };
    let keys = args[1].dims[1];
    let depth = width / mask.heads;
    let scale = 1.0 / sqrtf(depth as f32);
    let mut scores = vec![0.; keys];
    let length = |n: f32, limit: usize| {
        if n.is_finite() && n >= 0.0 && n as usize <= limit && (n as usize) as f32 == n {
            Ok(n as usize)
        } else { Err(AccelError::InvalidShape) }
    };
    if mask.padding_mask && args[3].data.iter().any(|&v| v != 0.0 && v != 1.0) {
        return Err(AccelError::InvalidShape);
    }
    for b in 0..batch {
        let (nq, nk) = if mask.valid_lengths {
            let lengths = args.last().unwrap().data;
            (length(lengths[2 * b], queries)?, length(lengths[2 * b + 1], keys)?)
        } else { (queries, keys) };
        for q in 0..nq {
            cancel.check()?;
            for h in 0..mask.heads {
                let dst = (b * queries + q) * width + h * depth;
                for (k, score) in scores.iter_mut().enumerate() {
                    if k >= nk || (mask.causal && k > q) ||
                        (mask.padding_mask && args[3].data[b * keys + k] == 0.0) {
                        *score = f32::NEG_INFINITY;
                        continue;
                    }
                    let src = (b * keys + k) * width + h * depth;
                    let mut dot = 0.0;
                    for c in 0..depth { dot += args[0].data[dst + c] * args[1].data[src + c] }
                    *score = dot * scale;
                }
                softmax(&mut scores);
                for (k, &p) in scores.iter().enumerate() {
                    if p == 0.0 { continue }
                    let src = (b * keys + k) * width + h * depth;
                    for c in 0..depth { out[dst + c] += p * args[2].data[src + c] }
                }
            }
        }
    }
    Ok(())
}
