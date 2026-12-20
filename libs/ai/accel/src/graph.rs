//! The model IR is topologically ordered. IDs index inputs first, immutable
//! weights next, then one result per node. State is private to a stream.
//! Operators use logical axes. A backend must account for any layout conversion.
use crate::{memory::elements, AccelError, AccelResult, AccessMode, BackendCapabilities,
    CancelToken, FenceBackend, FenceHandle, Precision, ResourcePool, StorageEncoding, StreamId,
    SubmissionGuard, SubmitOutcome, TensorSpec, TensorView, WorkloadClass};
use alloc::{sync::Arc, vec, vec::Vec};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PrecisionPolicy {
    pub compute: Precision,
    pub accumulate: Precision,
    pub reduce: Precision,
}

impl Default for PrecisionPolicy {
    fn default() -> Self {
        Self { compute: Precision::F32, accumulate: Precision::F32, reduce: Precision::F32 }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct GraphSignature {
    pub inputs: Vec<TensorSpec>,
    pub weights: Vec<TensorSpec>,
    pub states: Vec<TensorSpec>,
    pub outputs: Vec<TensorSpec>,
    pub precision: PrecisionPolicy,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ValueId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ConvAxis {
    pub stride: usize,
    pub dilation: usize,
    pub pad_before: usize,
    pub pad_after: usize,
}

impl Default for ConvAxis {
    fn default() -> Self { Self { stride: 1, dilation: 1, pad_before: 0, pad_after: 0 } }
}

impl ConvAxis {
    pub fn output_len(self, input: usize, kernel: usize) -> AccelResult<usize> {
        if self.stride == 0 || self.dilation == 0 || kernel == 0 || input == 0 {
            return Err(AccelError::InvalidShape);
        }
        let padded = input.checked_add(self.pad_before).and_then(|n| n.checked_add(self.pad_after))
            .ok_or(AccelError::Overflow)?;
        let window = (kernel - 1).checked_mul(self.dilation).and_then(|n| n.checked_add(1))
            .ok_or(AccelError::Overflow)?;
        Ok((padded.checked_sub(window).ok_or(AccelError::InvalidShape)? / self.stride) + 1)
    }
}

/// Q, K, V are [batch, time, channels] with contiguous heads. Optional
/// operands in order: key mask [batch, keys] (1 keeps a key), then
/// [batch, 2] exact integer query/key lengths. Invalid query rows and
/// fully masked rows produce zeros. Causal alignment starts at query zero.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Attention {
    pub heads: usize,
    pub causal: bool,
    pub padding_mask: bool,
    pub valid_lengths: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// Channels last. Filters [out, kernel..., in/groups], optional bias [out].
    Conv1d { axis: ConvAxis, groups: usize },
    Conv2d { axes: [ConvAxis; 2], groups: usize },
    /// Projects the last axis using [out, in] weights and optional bias.
    Conv1x1,
    /// [..., m, k] times [k, n].
    MatMul,
    Add, Mul, Sub, BiasAdd,
    Gelu, Silu, Relu, Sigmoid, Tanh,
    /// Normalize the last axis, optional scale and (for LayerNorm) bias.
    LayerNorm { epsilon: f32 },
    RmsNorm { epsilon: f32 },
    Softmax,
    Attention(Attention),
    Reshape(Vec<usize>),
    Transpose(Vec<usize>),
    Slice { axis: usize, start: usize, end: usize },
    Concat { axis: usize },
    Cast(StorageEncoding),
    /// Read the previous step. Writes forward their input and commit together
    /// after a successful step. Each slot permits at most one writer per step.
    StateRead(usize),
    StateWrite(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub op: Op,
    pub inputs: Vec<ValueId>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NeuralGraph {
    pub inputs: Vec<TensorSpec>,
    pub weights: Vec<TensorSpec>,
    pub states: Vec<TensorSpec>,
    pub nodes: Vec<Node>,
    pub outputs: Vec<ValueId>,
    pub precision: PrecisionPolicy,
}

impl NeuralGraph {
    /// Infer all intermediate shapes once, rejecting forward edges and
    /// invalid operand counts before a backend sees any untrusted indices.
    pub fn infer(&self) -> AccelResult<Vec<TensorSpec>> {
        if self.outputs.is_empty() { return Err(AccelError::InvalidShape) }
        for spec in self.inputs.iter().chain(&self.weights).chain(&self.states) {
            spec.required_bytes()?;
        }
        let mut values: Vec<_> = self.inputs.iter().chain(&self.weights).cloned().collect();
        let mut written = vec![false; self.states.len()];
        for node in &self.nodes {
            let args = node.inputs.iter().map(|id| values.get(id.0).ok_or(AccelError::InvalidResource))
                .collect::<AccelResult<Vec<_>>>()?;
            let result = node.op.infer(&args, &self.states)?;
            if let Op::StateWrite(slot) = node.op {
                if written[slot] { return Err(AccelError::InvalidResource) }
                written[slot] = true;
            }
            values.push(result);
        }
        if self.outputs.iter().any(|id| id.0 >= values.len()) { return Err(AccelError::InvalidResource) }
        Ok(values)
    }

    pub fn validate(&self) -> AccelResult<GraphSignature> {
        let values = self.infer()?;
        Ok(GraphSignature {
            inputs: self.inputs.clone(), weights: self.weights.clone(), states: self.states.clone(),
            outputs: self.outputs.iter().map(|id| values[id.0].clone()).collect(),
            precision: self.precision,
        })
    }
}

impl Op {
    fn infer(&self, args: &[&TensorSpec], states: &[TensorSpec]) -> AccelResult<TensorSpec> {
        use AccelError::InvalidShape;
        use Op::*;
        if let StateRead(slot) = *self {
            if !args.is_empty() { return Err(InvalidShape) }
            return states.get(slot).cloned().ok_or(AccelError::InvalidResource);
        }
        let x = args.first().ok_or(InvalidShape)?;
        let mut shape = x.shape.clone();
        let mut encoding = x.encoding;
        let width = *shape.last().ok_or(InvalidShape)?;
        let rank = shape.len();
        let bias = |i: usize, n: usize| args.get(i).is_none_or(|b| b.shape == [n]);
        if args.iter().any(|a| a.encoding != encoding) { return Err(InvalidShape) }
        match self {
            Conv1d { groups, .. } | Conv2d { groups, .. } => {
                let axes: &[ConvAxis] = match self {
                    Conv1d { axis, .. } => core::slice::from_ref(axis),
                    Conv2d { axes, .. } => axes,
                    _ => unreachable!(),
                };
                let filter = &args.get(1).ok_or(InvalidShape)?.shape;
                if rank != axes.len() + 2 || filter.len() != rank || *groups == 0 ||
                    width % groups != 0 || filter[rank - 1] != width / groups ||
                    filter[0] % groups != 0 || args.len() > 3 || !bias(2, filter[0]) {
                    return Err(InvalidShape);
                }
                for (i, axis) in axes.iter().enumerate() {
                    shape[i + 1] = axis.output_len(shape[i + 1], filter[i + 1])?;
                }
                shape[rank - 1] = filter[0];
            }
            MatMul | Conv1x1 => {
                let [a, b] = args.get(1).ok_or(InvalidShape)?.shape[..] else { return Err(InvalidShape) };
                let (k, n) = if matches!(self, MatMul) {
                    if args.len() != 2 || rank < 2 { return Err(InvalidShape) }
                    (a, b)
                } else {
                    if args.len() > 3 || !bias(2, a) { return Err(InvalidShape) }
                    (b, a)
                };
                if k != width { return Err(InvalidShape) }
                shape[rank - 1] = n;
            }
            Add | Mul | Sub if args.len() == 2 && shape == args[1].shape => {}
            BiasAdd if args.len() == 2 && bias(1, width) => {}
            Gelu | Silu | Relu | Sigmoid | Tanh | Softmax if args.len() == 1 => {}
            LayerNorm { epsilon } | RmsNorm { epsilon } => {
                let limit = if matches!(self, LayerNorm { .. }) { 3 } else { 2 };
                if !epsilon.is_finite() || *epsilon <= 0.0 || args.len() > limit ||
                    !bias(1, width) || !bias(2, width) { return Err(InvalidShape) }
            }
            Attention(mask) => {
                let [batch, _, channels] = shape[..] else { return Err(InvalidShape) };
                let count = 3 + usize::from(mask.padding_mask) + usize::from(mask.valid_lengths);
                if mask.heads == 0 || channels % mask.heads != 0 || args.len() != count ||
                    args[1].shape != args[2].shape || args[1].shape.len() != 3 ||
                    args[1].shape[0] != batch || args[1].shape[2] != channels ||
                    (mask.padding_mask && args[3].shape != [batch, args[1].shape[1]]) ||
                    (mask.valid_lengths && args[count - 1].shape != [batch, 2]) {
                    return Err(InvalidShape);
                }
            }
            Reshape(dims) if args.len() == 1 && elements(dims)? == elements(&shape)? => {
                shape.clone_from(dims);
            }
            Transpose(axes) if args.len() == 1 && axes.len() == rank => {
                let mut used = vec![false; rank];
                for (i, &axis) in axes.iter().enumerate() {
                    if axis >= rank || used[axis] { return Err(InvalidShape) }
                    used[axis] = true;
                    shape[i] = x.shape[axis];
                }
            }
            Slice { axis, start, end } if args.len() == 1 && *axis < rank &&
                start < end && *end <= shape[*axis] => shape[*axis] = end - start,
            Concat { axis } if *axis < rank => {
                for arg in &args[1..] {
                    if arg.shape.len() != rank ||
                        arg.shape.iter().enumerate().any(|(i, &n)| i != *axis && n != shape[i]) {
                        return Err(InvalidShape);
                    }
                    shape[*axis] = shape[*axis].checked_add(arg.shape[*axis]).ok_or(AccelError::Overflow)?;
                }
            }
            Cast(to) if args.len() == 1 => encoding = *to,
            StateWrite(slot) if args.len() == 1 => {
                let state = states.get(*slot).ok_or(AccelError::InvalidResource)?;
                if state.shape != shape || state.encoding != encoding { return Err(InvalidShape) }
            }
            _ => return Err(InvalidShape),
        }
        TensorSpec::dense(shape, encoding)
    }
}

/// Immutable payloads in signature order, including any physical padding.
/// The adapter supplies the verified digest of the ordered weight set.
#[derive(Clone, Debug)]
pub struct Weights {
    hash: [u8; 32],
    blobs: Arc<[Arc<[u8]>]>,
}

impl Weights {
    pub fn new(hash: [u8; 32], blobs: Vec<Arc<[u8]>>) -> Self {
        Self { hash, blobs: blobs.into() }
    }

    pub fn blobs(&self) -> &[Arc<[u8]>] { &self.blobs }
    pub fn hash(&self) -> [u8; 32] { self.hash }

    pub fn validate(&self, specs: &[TensorSpec]) -> AccelResult<()> {
        if self.blobs.len() != specs.len() { return Err(AccelError::InvalidResource) }
        for (blob, spec) in self.blobs.iter().zip(specs) {
            if blob.len() != spec.required_bytes()? { return Err(AccelError::InvalidResource) }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct CompiledGraphHandle {
    stream: StreamId,
    id: u64,
    signature: Arc<GraphSignature>,
    weights: Weights,
}

impl CompiledGraphHandle {
    pub fn stream(&self) -> StreamId { self.stream }
    pub fn id(&self) -> u64 { self.id }
    pub fn signature(&self) -> &GraphSignature { &self.signature }
    pub fn weights(&self) -> &Weights { &self.weights }
}

#[derive(Clone, Debug)]
pub struct OwnedBindings {
    pub compiled: CompiledGraphHandle,
    pub inputs: Vec<TensorView>,
    pub outputs: Vec<TensorView>,
    pub states: Vec<TensorView>,
    pub reset_state: bool,
    pub wait_for: Vec<FenceHandle>,
    pub class: WorkloadClass,
}

impl<B, M> ResourcePool<B, M> {
    pub fn issue_graph(&mut self, graph: &NeuralGraph, weights: Weights) -> AccelResult<CompiledGraphHandle> {
        let signature = graph.validate()?;
        weights.validate(&signature.weights)?;
        Ok(CompiledGraphHandle {
            stream: self.stream(), id: self.issue()?, signature: Arc::new(signature), weights,
        })
    }

    /// Resolve waits on the worker. A foreign producer needs an explicit
    /// bridge before this call, never a comparison of raw sequence numbers.
    pub fn bind(&self, bindings: OwnedBindings) -> AccelResult<SubmissionGuard> {
        self.stream().check(bindings.compiled.stream)?;
        let signature = bindings.compiled.signature();
        for (views, specs, access) in [
            (&bindings.inputs, &signature.inputs, AccessMode::ReadOnly),
            (&bindings.outputs, &signature.outputs, AccessMode::ReadWrite),
            (&bindings.states, &signature.states, AccessMode::ReadWrite),
        ] {
            if views.len() != specs.len() { return Err(AccelError::InvalidResource) }
            for (view, spec) in views.iter().zip(specs) {
                self.resolve(view.mapping())?;
                if view.access() != access || view.spec() != spec { return Err(AccelError::InvalidResource) }
            }
        }
        for wait in bindings.wait_for {
            match self.state(wait)? {
                crate::FenceState::Completed => {}
                crate::FenceState::Pending => return Err(AccelError::WouldBlock),
                crate::FenceState::Cancelled => return Err(AccelError::Cancelled),
                crate::FenceState::Failed(e) => return Err(e),
            }
        }
        let mut views = bindings.inputs;
        views.extend(bindings.outputs);
        views.extend(bindings.states);
        Ok(SubmissionGuard::new(views, bindings.compiled))
    }
}

/// Compile whole exact-shape graphs. Adapters use ResourcePool::bind and
/// ResourcePool::submit (or equivalent), retaining the plan and all its
/// bindings until hardware stops accessing them, including on cancellation.
pub trait NeuralGraphBackend: FenceBackend {
    fn compile(&mut self, graph: &NeuralGraph, weights: Weights) -> AccelResult<CompiledGraphHandle>;
    fn enqueue(&mut self, bindings: OwnedBindings, cancel: CancelToken) -> SubmitOutcome<FenceHandle>;
    fn destroy(&mut self, compiled: CompiledGraphHandle) -> AccelResult<()>;
}

/// Synchronous small-matrix kernels on an inference worker. The right
/// operand has n rows of k elements in the declared storage format.
pub trait CpuMatrixBackend {
    fn caps(&self) -> &BackendCapabilities;
    fn matmul_nt(&mut self, a: &[f32], b: &[u8], encoding: StorageEncoding,
        mnk: [usize; 3], out: &mut [f32]) -> AccelResult<()>;
    fn conv1d_small(&mut self, input: &[f32], weights: &[f32], axis: ConvAxis,
        time_in_out_kernel: [usize; 4], out: &mut [f32]) -> AccelResult<()> {
        let _ = (input, weights, axis, time_in_out_kernel, out);
        Err(AccelError::Unsupported(crate::UnsupportedReason::Operation))
    }
}
