#![forbid(unsafe_code)]
//! Partition the validated WebNN DAG at operations that require an extended
//! kernel or a matrix adapter. Subgraphs exchange immutable dense tensors.

use crate::budget::{self, Budget, Charge};
use makepad_ai_accel as accel;
use accel::{AccelError, BackendCapabilities, BackendId, CancelToken, DeviceId, NeuralGraph,
    Node, Op, Precision, StorageEncoding, SubmitOutcome, TensorSpec, ValueId, Weights};
use makepad_web_types::ai::*;
use WebNnError::{Aborted, InvalidGraph, NotSupported, QuotaExceeded};
use WebNnOpKind::*;
use WebNnOpOptions as Opt;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};

type Result<T> = std::result::Result<T, WebNnError>;

fn error(e: AccelError) -> WebNnError {
    match e {
        AccelError::Cancelled => Aborted,
        AccelError::Unsupported(_) => NotSupported,
        AccelError::InvalidShape | AccelError::InvalidLayout => InvalidGraph,
        AccelError::Overflow => QuotaExceeded,
        _ => WebNnError::ExecutionFailed(format!("{e:?}")),
    }
}

pub(crate) struct Target {
    pub caps: BackendCapabilities,
    device: WebNnDeviceType,
}

impl Target {
    pub fn select(preference: WebNnDeviceType, reference: bool) -> Self {
        #[cfg(all(feature = "coreml", target_os = "macos"))]
        if !reference && preference == WebNnDeviceType::Npu {
            use accel::FenceBackend;
            if let Ok(backend) = makepad_ai_coreml::CoreMlBackend::new(std::env::temp_dir(), Default::default()) {
                return Self { caps: backend.caps().clone(), device: preference }
            }
        }
        if !reference && preference == WebNnDeviceType::Gpu {
            #[cfg(all(feature = "metal", target_os = "macos"))]
            if let Ok(caps) = makepad_ai_metal::MetalAccelBackend::probe() {
                return Self { caps, device: preference }
            }
            #[cfg(all(feature = "cuda", any(target_os = "linux", target_os = "windows")))]
            if let Ok(caps) = makepad_ai_cuda::CudaAccelBackend::probe() {
                return Self { caps, device: preference }
            }
            #[cfg(all(feature = "vulkan", any(target_os = "linux", target_os = "android")))]
            if let Ok(caps) = makepad_ai_vulkan::VulkanAccelBackend::probe() {
                return Self { caps, device: preference }
            }
        }
        let device = WebNnDeviceType::Cpu;
        #[cfg(feature = "cpu-matrix")]
        if !reference {
            use accel::CpuMatrixBackend;
            let caps = makepad_ai_cpu_matrix::CpuMatrix::new().caps().clone();
            if caps.matrix_precisions.contains(&Precision::F32) {
                return Self { caps, device }
            }
        }
        let mut caps = BackendCapabilities::new(DeviceId { backend: BackendId::CpuScalar, ordinal: 0 });
        caps.name = "Reference".into();
        caps.matrix_precisions.push(Precision::F32);
        Self { caps, device }
    }

    pub fn capabilities(&self) -> WebNnCapabilities {
        use WebNnDtype::*;
        let max = budget::limit(self.caps.device_memory_bytes);
        WebNnCapabilities {
            available: max != 0, backend_name: self.caps.name.clone(), device_type: self.device,
            supported_dtypes: vec![Float32, Int32, Uint32, Int8, Uint8],
            supported_ops: vec![Conv1d, Conv2d, MatMul, Gemm, BiasAdd, Add, Sub, Mul, Div, Pow,
                Relu, Gelu, Silu, Sigmoid, Tanh, LayerNormalization, BatchNormalization,
                Softmax, ScaledDotProductAttention, Reshape, Transpose, Slice, Concat, Cast,
                AveragePool2d, MaxPool2d, Resample2d, Gather, ReduceMean, ReduceSum, ReduceMax,
                ReduceMin, Exp, Log, Sqrt, Abs, Neg, Clamp, Where, QuantizeLinear, DequantizeLinear],
            max_tensor_bytes: max, max_context_vram_bytes: max,
        }
    }
}

#[derive(Clone)]
pub(crate) enum Data {
    Float(Arc<[f32]>),
    Packed(WebNnDtype, Arc<[u8]>),
}

impl Data {
    pub fn zeros(dtype: WebNnDtype, bytes: usize) -> Self {
        match dtype {
            WebNnDtype::Float32 => Self::Float(vec![0.; bytes / 4].into()),
            _ => Self::Packed(dtype, vec![0; bytes].into()),
        }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        match self {
            Self::Float(values) => {
                for (value, &bits) in Arc::make_mut(values).iter_mut().zip(bytes.as_chunks::<4>().0) {
                    *value = f32::from_le_bytes(bits);
                }
            }
            Self::Packed(_, data) => Arc::make_mut(data).copy_from_slice(bytes),
        }
    }

    pub fn bytes(&self) -> Vec<u8> {
        match self {
            Self::Float(x) => x.iter().flat_map(|v| v.to_le_bytes()).collect(),
            Self::Packed(_, data) => data.to_vec(),
        }
    }

    fn scalar(&self, index: usize) -> f64 {
        use WebNnDtype::*;
        match self {
            Self::Float(x) => x[index] as f64,
            Self::Packed(Int8, x) => x[index] as i8 as f64,
            Self::Packed(Uint8, x) => x[index] as f64,
            Self::Packed(Int32, x) => i32::from_le_bytes(x.as_chunks::<4>().0[index]) as f64,
            Self::Packed(Uint32, x) => u32::from_le_bytes(x.as_chunks::<4>().0[index]) as f64,
            _ => unreachable!(),
        }
    }

    fn floats(&self) -> Result<&Arc<[f32]>> {
        match self { Self::Float(x) => Ok(x), _ => Err(InvalidGraph) }
    }
}

pub(crate) struct Plan {
    pub graph: WebNnGraphIr,
    pub digest: u64,
    pub inputs: Vec<(String, u32)>,
    pub workspace: u64,
    _constants: Charge,
    stages: Vec<Stage>,
}

enum Stage {
    Neural {
        inputs: Vec<u32>,
        outputs: Vec<u32>,
        handle: accel::CompiledGraphHandle,
        executor: Mutex<accel::ReferenceExecutor>,
        #[cfg(all(feature = "coreml", target_os = "macos"))]
        coreml: Option<coreml::Program>,
    },
    Matrix(u32),
    Extended(u32),
}

#[derive(Default)]
struct Partition {
    neural: Vec<u32>,
    kernels: Vec<Stage>,
}

fn dims(shape: &[u32]) -> Vec<usize> {
    if shape.is_empty() { vec![1] } else { shape.iter().map(|&n| n as usize).collect() }
}

fn operation(node: &WebNnNode) -> (WebNnOpKind, &[u32], &Opt) {
    let WebNnOperand::Op { kind, inputs, options } = &node.operand else { unreachable!() };
    (*kind, inputs, options)
}

impl Plan {
    // In-memory cache only. Check complete IR equality on every hash hit.
    pub fn digest(graph: &WebNnGraphIr) -> u64 {
        let mut hash = DefaultHasher::new();
        graph.outputs.hash(&mut hash);
        for node in &graph.nodes {
            node.desc.hash(&mut hash);
            match &node.operand {
                WebNnOperand::Input(name) => name.hash(&mut hash),
                WebNnOperand::Constant(bytes) => bytes.hash(&mut hash),
                WebNnOperand::Op { kind, inputs, options } => {
                    kind.hash(&mut hash);
                    inputs.hash(&mut hash);
                    format!("{options:?}").hash(&mut hash);
                }
            }
        }
        hash.finish()
    }

    pub fn compile(graph: &WebNnGraphIr, digest: u64, target: &Target, budget: &Arc<Budget>, cancel: &CancelToken)
        -> Result<Self> {
        let mut inputs = Vec::new();
        let mut names = HashSet::new();
        if graph.outputs.is_empty() { return Err(InvalidGraph) }
        for (name, index) in &graph.outputs {
            if name.is_empty() || !names.insert(name) || *index as usize >= graph.nodes.len() {
                return Err(InvalidGraph)
            }
        }
        names.clear();
        let mut constants = 0u64;
        let mut workspace = 0u64;
        // A node joins the earliest subgraph with all its inputs available,
        // even when an unrelated extended kernel intervenes in builder order.
        let mut partitions = Vec::<Partition>::new();
        let mut ready = vec![0; graph.nodes.len()];
        let mut export = vec![false; graph.nodes.len()];
        for &(_, output) in &graph.outputs { export[output as usize] = true }
        for (i, node) in graph.nodes.iter().enumerate() {
            cancel.check().map_err(error)?;
            let bytes = node.desc.byte_len()?;
            if bytes > budget::limit(target.caps.device_memory_bytes) { return Err(QuotaExceeded) }
            if node.desc.dtype == WebNnDtype::Float16 { return Err(NotSupported) }
            match &node.operand {
                WebNnOperand::Input(name) => {
                    if name.is_empty() || !names.insert(name) { return Err(InvalidGraph) }
                    inputs.push((name.clone(), i as u32));
                }
                WebNnOperand::Constant(data) => {
                    if data.len() as u64 != bytes { return Err(InvalidGraph) }
                    constants = constants.checked_add(bytes).ok_or(QuotaExceeded)?;
                    if node.desc.dtype == WebNnDtype::Float32 {
                        workspace = workspace.checked_add(bytes).ok_or(QuotaExceeded)?;
                    }
                }
                WebNnOperand::Op { kind, inputs: ids, options } => {
                    let args = ids.iter().map(|&v| graph.nodes[..i].get(v as usize)
                        .map(|n| &n.desc).ok_or(InvalidGraph)).collect::<Result<Vec<_>>>()?;
                    let desc = infer_desc(*kind, &args, options, Some(node.desc.shape.clone()), Some(node.desc.dtype))?;
                    if desc.shape != node.desc.shape || desc.dtype != node.desc.dtype { return Err(InvalidGraph) }
                    let layer = ids.iter().map(|&id| ready[id as usize]).max().ok_or(InvalidGraph)?;
                    if layer == partitions.len() { partitions.push(Partition::default()) }
                    let part = &mut partitions[layer];
                    let stage = match (*kind, options) {
                        (MatMul, _) if matches!(target.caps.device.backend, BackendId::CpuMatrix |
                            BackendId::Vulkan | BackendId::Cuda | BackendId::Metal) => Stage::Matrix(i as u32),
                        (AveragePool2d | MaxPool2d | Resample2d | Gather | ReduceMean | ReduceSum |
                            ReduceMax | ReduceMin | Div | Pow | Exp | Log | Sqrt | Abs | Neg | Clamp |
                            Where | QuantizeLinear | DequantizeLinear | BatchNormalization, _) => Stage::Extended(i as u32),
                        (Slice, Opt::Slice { strides, .. }) if strides.iter().any(|&s| s != 1) => Stage::Extended(i as u32),
                        (Add | Sub | Mul, _) if args[0].shape != args[1].shape &&
                            !(*kind == Add && args[0].shape.last().is_some_and(|&n| args[1].shape == [n])) =>
                            Stage::Extended(i as u32),
                        (Gemm, Opt::Gemm { alpha, beta, .. }) if *alpha != 1.0 || *beta != 1.0 ||
                            (args.len() == 3 && args[2].shape != [desc.shape[1]]) => Stage::Extended(i as u32),
                        (Cast | Reshape, _) if desc.dtype != WebNnDtype::Float32 ||
                            args[0].dtype != WebNnDtype::Float32 => Stage::Extended(i as u32),
                        (ScaledDotProductAttention, Opt::Attention { scale, .. }) if
                            *scale != 1.0 / (desc.shape[2] as f32).sqrt() => return Err(NotSupported),
                        _ => {
                            for &id in ids {
                                if ready[id as usize] != layer { export[id as usize] = true }
                            }
                            part.neural.push(i as u32);
                            ready[i] = layer;
                            continue;
                        }
                    };
                    for &id in ids { export[id as usize] = true }
                    ready[i] = layer + 1;
                    workspace = workspace.checked_add(bytes).ok_or(QuotaExceeded)?;
                    if matches!(stage, Stage::Matrix(_)) {
                        let lhs = args[0].byte_len()?;
                        let rhs = args[1].byte_len()?;
                        let staging = if target.device == WebNnDeviceType::Gpu {
                            2 * (lhs + rhs + bytes)
                        } else { rhs };
                        workspace = workspace.checked_add(staging).ok_or(QuotaExceeded)?;
                    }
                    part.kernels.push(stage);
                }
            }
        }
        let charge = budget.reserve(constants)?;
        let mut stages = Vec::new();
        let mut pool = accel::ResourcePool::<(), ()>::new(
            DeviceId { backend: BackendId::CpuScalar, ordinal: 0 }, 0, 0).map_err(error)?;
        for part in partitions {
            cancel.check().map_err(error)?;
            if part.neural.iter().any(|&i| export[i as usize]) {
                stages.push(neural(graph, &part.neural, &export, &mut pool, &mut workspace, target)?);
            }
            stages.extend(part.kernels);
        }
        Ok(Self { graph: graph.clone(), digest, inputs, workspace, _constants: charge, stages })
    }

    pub fn run<'a>(&self, target: &Target, cancel: &CancelToken, inputs: impl Iterator<Item = (u32, &'a Data)>)
        -> Result<(Vec<Option<Data>>, WebNnDispatchStats)> {
        let mut stats = WebNnDispatchStats { backend_tier: 2, ..Default::default() };
        let mut values = vec![None; self.graph.nodes.len()];
        for (index, value) in inputs {
            values[index as usize] = Some(value.clone());
            if target.device == WebNnDeviceType::Cpu { stats.zero_copy_tensors += 1 }
        }
        for (index, node) in self.graph.nodes.iter().enumerate() {
            if let WebNnOperand::Constant(bytes) = &node.operand {
                cancel.check().map_err(error)?;
                values[index] = Some(if node.desc.dtype == WebNnDtype::Float32 {
                    stats.host_copied_bytes += bytes.len() as u64;
                    Data::Float(bytes.as_chunks::<4>().0.iter().copied().map(f32::from_le_bytes).collect())
                } else { Data::Packed(node.desc.dtype, bytes.clone()) });
            }
        }
        for stage in &self.stages {
            cancel.check().map_err(error)?;
            match stage {
                Stage::Neural { inputs, outputs, handle, executor,
                    #[cfg(all(feature = "coreml", target_os = "macos"))]
                    coreml,
                } => {
                    let args = inputs.iter().zip(&handle.signature().inputs).map(|(&id, spec)| {
                        let data = values[id as usize].as_ref().ok_or(InvalidGraph)?.floats()?;
                        accel::Tensor::new(spec.shape.clone(), data.clone()).map_err(error)
                    }).collect::<Result<Vec<_>>>()?;
                    let reference = || executor.lock().unwrap().run(&args, cancel).map_err(error);
                    #[cfg(all(feature = "coreml", target_os = "macos"))]
                    let result = match coreml {
                        Some(program) => match program.run(&args, cancel, &mut stats) {
                            Err(AccelError::Unsupported(_)) => reference()?,
                            other => other.map_err(error)?,
                        },
                        None => reference()?,
                    };
                    #[cfg(not(all(feature = "coreml", target_os = "macos")))]
                    let result = reference()?;
                    for (&id, tensor) in outputs.iter().zip(result) {
                        values[id as usize] = Some(Data::Float(tensor.data));
                    }
                }
                Stage::Matrix(id) | Stage::Extended(id) => {
                    let node = &self.graph.nodes[*id as usize];
                    let (kind, indices, options) = operation(node);
                    let args: Vec<_> = indices.iter().map(|&i| Arg {
                        data: values[i as usize].as_ref().unwrap(),
                        shape: &self.graph.nodes[i as usize].desc.shape,
                    }).collect();
                    let data = if matches!(stage, Stage::Matrix(_)) {
                        matrix(target, &args, cancel, &mut stats)?
                    } else { extended(kind, options, &args, &node.desc, cancel)? };
                    values[*id as usize] = Some(data);
                }
            }
        }
        cancel.check().map_err(error)?;
        Ok((values, stats))
    }
}

fn neural(graph: &WebNnGraphIr, group: &[u32], export: &[bool], pool: &mut accel::ResourcePool<(), ()>,
    workspace: &mut u64, target: &Target) -> Result<Stage> {
    let mut ir = NeuralGraph::default();
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    let mut ids = HashMap::new();
    let mut produced = HashSet::new();
    for &id in group {
        for &arg in operation(&graph.nodes[id as usize]).1 {
            if produced.contains(&arg) || ids.contains_key(&arg) { continue }
            let desc = &graph.nodes[arg as usize].desc;
            ids.insert(arg, ValueId(ir.inputs.len()));
            ir.inputs.push(TensorSpec::dense(dims(&desc.shape), StorageEncoding::F32).map_err(error)?);
            inputs.push(arg);
        }
        produced.insert(id);
    }
    let base = inputs.len();
    let mut add = |op, inputs: Vec<ValueId>| {
        let id = ValueId(base + ir.nodes.len());
        ir.nodes.push(Node { op, inputs });
        id
    };
    for &index in group {
        let node = &graph.nodes[index as usize];
        let (kind, args, options) = operation(node);
        let mut values: Vec<_> = args.iter().map(|v| ids[v]).collect();
        let x = &graph.nodes[args[0] as usize].desc.shape;
        let rank = x.len();
        let result = match (kind, options) {
            (Conv1d | Conv2d, Opt::Conv { padding, strides, dilations, groups }) => {
                let axis = |i: usize| accel::ConvAxis {
                    stride: strides[i] as usize, dilation: dilations[i] as usize,
                    pad_before: padding[i][0] as usize, pad_after: padding[i][1] as usize,
                };
                let groups = *groups as usize;
                let op = if kind == Conv1d { Op::Conv1d { axis: axis(0), groups } }
                    else { Op::Conv2d { axes: [axis(0), axis(1)], groups } };
                let mut permutation: Vec<_> = (0..rank).collect();
                permutation[1..].rotate_left(1);
                // The accelerator consumes N(H)WC data and O(H)WI filters.
                for v in &mut values[..2] { *v = add(Op::Transpose(permutation.clone()), vec![*v]) }
                let y = add(op, values);
                permutation[1..].rotate_right(2);
                add(Op::Transpose(permutation), vec![y])
            }
            (Gemm, Opt::Gemm { transpose_a, transpose_b, .. }) => {
                for (i, flag) in [*transpose_a, *transpose_b].into_iter().enumerate() {
                    if flag { values[i] = add(Op::Transpose(vec![1, 0]), vec![values[i]]) }
                }
                let y = add(Op::MatMul, values[..2].to_vec());
                if values.len() == 3 { add(Op::BiasAdd, vec![y, values[2]]) } else { y }
            }
            (LayerNormalization, Opt::Normalization { axes, epsilon }) => {
                let axes: Vec<_> = axes.iter().map(|&i| i as usize).collect();
                let mut perm: Vec<_> = (0..rank).filter(|i| !axes.contains(i)).collect();
                let width = axes.iter().map(|&i| x[i] as usize).product();
                let mut shape: Vec<_> = perm.iter().map(|&i| x[i] as usize).collect();
                shape.push(width);
                perm.extend(axes);
                let transpose = !perm.is_sorted();
                if transpose { values[0] = add(Op::Transpose(perm.clone()), vec![values[0]]) }
                if shape.len() < rank {
                    values[0] = add(Op::Reshape(shape.clone()), vec![values[0]]);
                    for v in &mut values[1..] { *v = add(Op::Reshape(vec![width]), vec![*v]) }
                }
                let mut y = add(Op::LayerNorm { epsilon: *epsilon }, values);
                if shape.len() < rank {
                    y = add(Op::Reshape(perm.iter().map(|&i| x[i] as usize).collect()), vec![y]);
                }
                if transpose {
                    let mut inverse = vec![0; rank];
                    for (i, &axis) in perm.iter().enumerate() { inverse[axis] = i }
                    y = add(Op::Transpose(inverse), vec![y]);
                }
                y
            }
            (Softmax, Opt::Axis(axis)) if *axis as usize != rank - 1 => {
                let mut perm: Vec<_> = (0..rank).collect();
                perm.swap(*axis as usize, rank - 1);
                let moved = add(Op::Transpose(perm.clone()), values);
                let y = add(Op::Softmax, vec![moved]);
                add(Op::Transpose(perm), vec![y])
            }
            (Slice, Opt::Slice { starts, sizes, .. }) => {
                let mut y = values[0];
                for axis in 0..rank {
                    if sizes[axis] == x[axis] { continue }
                    let start = starts[axis] as usize;
                    y = add(Op::Slice { axis, start, end: start + sizes[axis] as usize }, vec![y]);
                }
                y
            }
            (Transpose, Opt::Transpose { permutation }) if permutation.is_empty() => values[0],
            _ => {
                let op = match (kind, options) {
                    (MatMul, _) => Op::MatMul,
                    (Add, _) if *x != graph.nodes[args[1] as usize].desc.shape => Op::BiasAdd,
                    (Add, _) => Op::Add, (BiasAdd, _) => Op::BiasAdd, (Mul, _) => Op::Mul, (Sub, _) => Op::Sub,
                    (Relu, _) => Op::Relu, (Gelu, _) => Op::Gelu, (Silu, _) => Op::Silu,
                    (Sigmoid, _) => Op::Sigmoid, (Tanh, _) => Op::Tanh, (Softmax, _) => Op::Softmax,
                    (Reshape, _) => Op::Reshape(dims(&node.desc.shape)),
                    (Transpose, Opt::Transpose { permutation }) => Op::Transpose(dims(permutation)),
                    (Concat, Opt::Axis(axis)) => Op::Concat { axis: *axis as usize },
                    (Cast, _) => Op::Cast(StorageEncoding::F32),
                    (ScaledDotProductAttention, Opt::Attention { causal, .. }) => Op::Attention(accel::Attention {
                        heads: 1, causal: *causal, padding_mask: false, valid_lengths: false,
                    }),
                    _ => return Err(NotSupported),
                };
                add(op, values)
            }
        };
        ids.insert(index, result);
        if export[index as usize] {
            ir.outputs.push(result);
            outputs.push(index);
        }
    }
    let specs = ir.infer().map_err(error)?;
    for (node, spec) in ir.nodes.iter().zip(&specs[base..]) {
        if matches!(node.op, Op::Reshape(_) | Op::Cast(_)) { continue }
        let bytes = spec.required_bytes().map_err(error)? as u64;
        *workspace = workspace.checked_add(bytes).ok_or(QuotaExceeded)?;
        if matches!(node.op, Op::Attention(_)) {
            let keys = specs[node.inputs[1].0].shape[1];
            *workspace = workspace.checked_add(keys as u64 * 4).ok_or(QuotaExceeded)?;
        }
    }
    let weights = Weights::new([0; 32], Vec::new());
    let handle = pool.issue_graph(&ir, weights.clone()).map_err(error)?;
    if target.device == WebNnDeviceType::Npu {
        for spec in ir.inputs.iter().chain(&handle.signature().outputs) {
            *workspace = workspace.checked_add(spec.required_bytes().map_err(error)? as u64).ok_or(QuotaExceeded)?;
        }
    }
    for (&index, spec) in outputs.iter().zip(&handle.signature().outputs) {
        if spec.shape != dims(&graph.nodes[index as usize].desc.shape) { return Err(InvalidGraph) }
    }
    #[cfg(all(feature = "coreml", target_os = "macos"))]
    let coreml = if target.device == WebNnDeviceType::Npu {
        Some(coreml::Program::new(ir.clone()).map_err(error)?)
    } else { None };
    let executor = accel::ReferenceExecutor::new(ir, weights).map_err(error)?;
    Ok(Stage::Neural { inputs, outputs, handle, executor: Mutex::new(executor),
        #[cfg(all(feature = "coreml", target_os = "macos"))]
        coreml,
    })
}

struct Arg<'a> {
    data: &'a Data,
    shape: &'a [u32],
}

fn elements(shape: &[u32]) -> usize {
    shape.iter().map(|&v| v as usize).product()
}

// Adapters own thread-affine driver objects. Keep just the stream and the
// shape-independent product kernel on the inference worker, never bindings.
#[derive(Default)]
struct MatrixWorker {
    router: accel::AccelRouter,
    kernel: Option<accel::KernelHandle>,
}

thread_local! {
    static MATRICES: std::cell::RefCell<HashMap<BackendId, MatrixWorker>> = std::cell::RefCell::default();
}

fn matrix(target: &Target, args: &[Arg<'_>], cancel: &CancelToken, stats: &mut WebNnDispatchStats)
    -> Result<Data> {
    let a = args[0].data.floats()?;
    let b = args[1].data.floats()?;
    let k = args[1].shape[0] as usize;
    let n = args[1].shape[1] as usize;
    let m = a.len() / k;
    let mut output = vec![0.; m * n];
    let device = target.caps.device.backend;
    let mut worker = match MATRICES.with_borrow_mut(|workers| workers.remove(&device)) {
        Some(worker) => worker,
        None => {
            let mut worker = MatrixWorker::default();
            if target.device == WebNnDeviceType::Gpu {
                worker.router.register(accel::Backend::Compute(compute_backend(device).map_err(error)?));
            }
            #[cfg(feature = "cpu-matrix")]
            worker.router.register(accel::Backend::Cpu(Box::new(makepad_ai_cpu_matrix::CpuMatrix::new())));
            worker
        }
    };
    let work = accel::Workload {
        class: accel::WorkloadClass::BackgroundAi, shapes: accel::ShapeMode::Static,
        precision: Precision::F32, tile: None, requires_capture: false, fallback: accel::Fallback::OnUnsupported,
    };
    let mut retain = true;
    let outcome = worker.router.dispatch(work, cancel, |backend, token| {
        let result = match backend {
            accel::Backend::Cpu(cpu) => {
                let mut weights = vec![0u8; b.len() * 4];
                for (i, &value) in b.iter().enumerate() {
                    if i % 4096 == 0 && token.check().is_err() { return SubmitOutcome::Cancelled }
                    let at = (i % n * k + i / n) * 4;
                    weights[at..at + 4].copy_from_slice(&value.to_le_bytes());
                }
                stats.host_copied_bytes += weights.len() as u64;
                // Bound the time between cancellation checks for tall products.
                a.chunks(k * 32).zip(output.chunks_mut(n * 32)).try_for_each(|(src, dst)| {
                    token.check()?;
                    cpu.matmul_nt(src, &weights, StorageEncoding::F32, [src.len() / k, n, k], dst)
                })
            }
            accel::Backend::Compute(gpu) => gpu_product(&mut **gpu, &mut worker.kernel,
                a, b, &mut output, [m, n, k], token, stats),
            _ => return SubmitOutcome::Unsupported(accel::UnsupportedReason::Backend),
        };
        match result {
            Ok(()) => SubmitOutcome::Accepted(()),
            Err(e) => { retain = false; e.into() }
        }
    });
    match outcome {
        SubmitOutcome::Accepted(()) => {
            if retain { MATRICES.with_borrow_mut(|workers| workers.insert(device, worker)); }
            stats.backend_tier = 1;
            Ok(Data::Float(output.into()))
        }
        SubmitOutcome::Cancelled => Err(Aborted),
        SubmitOutcome::Unsupported(_) => Err(NotSupported),
        other => Err(WebNnError::ExecutionFailed(format!("{other:?}"))),
    }
}

fn compute_backend(device: BackendId) -> accel::AccelResult<Box<dyn accel::ComputeBackend>> {
    match device {
        #[cfg(all(feature = "metal", target_os = "macos"))]
        BackendId::Metal => Ok(Box::new(makepad_ai_metal::MetalAccelBackend::new()?)),
        #[cfg(all(feature = "vulkan", any(target_os = "linux", target_os = "android")))]
        BackendId::Vulkan => Ok(Box::new(makepad_ai_vulkan::VulkanAccelBackend::new()?)),
        #[cfg(all(feature = "cuda", any(target_os = "linux", target_os = "windows")))]
        BackendId::Cuda => Ok(Box::new(makepad_ai_cuda::CudaAccelBackend::new()?)),
        _ => Err(AccelError::Unsupported(accel::UnsupportedReason::Backend)),
    }
}

fn gpu_product(gpu: &mut dyn accel::ComputeBackend, cached: &mut Option<accel::KernelHandle>,
    a: &[f32], b: &[f32], out: &mut [f32], [m, n, k]: [usize; 3], cancel: &CancelToken,
    stats: &mut WebNnDispatchStats) -> accel::AccelResult<()> {
    use accel::{KernelArg, MemDomain};
    let source = accel::SplashKernelSpec {
        file: "webnn.splash", entry: "product", constants: &[], source: r#"{
            product: {
                workgroup_size: 128
                lhs: shader.buffer(f32)
                rhs: shader.buffer(f32)
                dst: shader.buffer_rw(f32)
                rows: shader.uniform(u32)
                cols: shader.uniform(u32)
                depth: shader.uniform(u32)
                main: fn() {
                    let i = global_id().x
                    if i < self.rows * self.cols {
                        let row = i / self.cols
                        let col = i % self.cols
                        var sum = 0.0
                        for j in 0..self.depth {
                            sum += self.lhs[row * self.depth + j] * self.rhs[j * self.cols + col]
                        }
                        self.dst[i] = sum
                    }
                }
            }
        }"#,
    };
    if cached.is_none() { *cached = Some(gpu.compile_splash_ir(source)?) }
    let kernel = cached.as_ref().unwrap().clone();
    let mut buffers = Vec::new();
    let result = (|| {
        for values in [a, b, &*out] {
            let bytes = values.len() * 4;
            let buffer = gpu.alloc(bytes, MemDomain::DeviceLocal)?;
            stats.device_alloc_bytes += bytes as u64;
            buffers.push(buffer);
        }
        for (src, dst) in [a, b].iter().zip(&buffers) {
            let bytes: Vec<_> = src.iter().flat_map(|x| x.to_le_bytes()).collect();
            gpu.h2d(dst, 0, &bytes)?;
            stats.host_copied_bytes += bytes.len() as u64 * 2;
        }
        let launch = accel::Launch { grid: [out.len().div_ceil(128) as u32, 1, 1], block: [128, 1, 1], shared_mem: 0 };
        gpu.launch_kernel(kernel, launch, Arc::new([
            ("lhs".into(), KernelArg::Buffer(buffers[0].clone(), 0)),
            ("rhs".into(), KernelArg::Buffer(buffers[1].clone(), 0)),
            ("dst".into(), KernelArg::Buffer(buffers[2].clone(), 0)),
            ("rows".into(), KernelArg::U32(m as u32)), ("cols".into(), KernelArg::U32(n as u32)),
            ("depth".into(), KernelArg::U32(k as u32)),
        ]))?;
        let fence = match gpu.submit_batch(accel::WorkloadClass::BackgroundAi, cancel.clone()) {
            SubmitOutcome::Accepted(fence) => fence,
            SubmitOutcome::Cancelled => return Err(AccelError::Cancelled),
            SubmitOutcome::Unsupported(reason) => return Err(AccelError::Unsupported(reason)),
            _ => return Err(AccelError::DeviceLost),
        };
        gpu.sync()?;
        let state = gpu.fence_state(fence)?;
        gpu.release_fence(fence)?;
        cancel.check()?;
        if state != accel::FenceState::Completed { return Err(AccelError::DeviceLost) }
        let mut bytes = vec![0; out.len() * 4];
        gpu.d2h(&buffers[2], 0, &mut bytes)?;
        stats.host_copied_bytes += bytes.len() as u64 * 2;
        for (v, &bits) in out.iter_mut().zip(bytes.as_chunks::<4>().0) { *v = f32::from_le_bytes(bits) }
        Ok(())
    })();
    for buffer in buffers { gpu.free(buffer)? }
    result
}

fn broadcast_index(mut index: usize, shape: &[u32], input: &[u32]) -> usize {
    if input == shape { return index }
    let mut offset = 0;
    let mut stride = 1;
    for (&extent, &n) in shape.iter().rev().zip(input.iter().rev()) {
        if n != 1 { offset += index % extent as usize * stride }
        index /= extent as usize;
        stride *= n as usize;
    }
    offset
}

fn reduce(kind: WebNnOpKind, input: &Arg<'_>, axes: &[u32], count: usize, cancel: &CancelToken) -> Result<Data> {
    let identity = match kind { ReduceMax => f32::NEG_INFINITY, ReduceMin => f32::INFINITY, _ => 0.0 };
    let mut out = vec![identity; count];
    let mut reduced = input.shape.to_vec();
    for &axis in axes { reduced[axis as usize] = 1 }
    let x = input.data.floats()?;
    for (i, &v) in x.iter().enumerate() {
        if i % 1024 == 0 { cancel.check().map_err(error)? }
        let y = &mut out[broadcast_index(i, input.shape, &reduced)];
        *y = match kind { ReduceMax => y.max(v), ReduceMin => y.min(v), _ => *y + v };
    }
    if kind == ReduceMean {
        let n = (x.len() / count) as f32;
        for v in &mut out { *v /= n }
    }
    Ok(Data::Float(out.into()))
}

fn pool(kind: WebNnOpKind, input: &Arg<'_>, output: &[u32], options: &Opt, cancel: &CancelToken) -> Result<Data> {
    let Opt::Pool { window, padding, strides, dilations } = options else { return Err(InvalidGraph) };
    let (h, w) = (input.shape[2] as usize, input.shape[3] as usize);
    let (oh, ow) = (output[2] as usize, output[3] as usize);
    let x = input.data.floats()?;
    let mut out = vec![0.; elements(output)];
    // Intersect with the source first. A large padded window must never
    // cause work proportional to the number of padding elements.
    let range = |axis: usize, pos: usize, size: usize| {
        let start = pos as i64 * i64::from(strides[axis]) - i64::from(padding[axis][0]);
        let step = i64::from(dilations[axis]);
        let first = (-start + step - 1).max(0) / step;
        let end = ((size as i64 - start + step - 1) / step).min(i64::from(window[axis]));
        (first..end).map(move |i| (start + i * step) as usize)
    };
    for (i, y) in out.iter_mut().enumerate() {
        let base = i / (oh * ow) * h * w;
        let mut acc = if kind == MaxPool2d { f32::NEG_INFINITY } else { 0.0 };
        let mut count = 0usize;
        for row in range(0, i / ow % oh, h) {
            cancel.check().map_err(error)?;
            for col in range(1, i % ow, w) {
                let v = x[base + row * w + col];
                if kind == MaxPool2d { acc = acc.max(v) } else { acc += v }
                count += 1;
            }
        }
        if count == 0 { return Err(InvalidGraph) }
        *y = if kind == MaxPool2d { acc } else { acc / count as f32 };
    }
    Ok(Data::Float(out.into()))
}

fn resample(index: usize, input: &Arg<'_>, shape: &[u32], axes: [u32; 2], linear: bool) -> f32 {
    let mut base = 0;
    for axis in 0..shape.len() {
        if axes.contains(&(axis as u32)) { continue }
        let pos = index / elements(&shape[axis + 1..]) % shape[axis] as usize;
        base += pos * elements(&input.shape[axis + 1..]);
    }
    let [[a, b], [c, d]] = axes.map(|axis| {
        let i = axis as usize;
        let n = input.shape[i] as f64;
        let pos = index / elements(&shape[i + 1..]) % shape[i] as usize;
        let src = ((pos as f64 + 0.5) * n / shape[i] as f64 - 0.5).clamp(0.0, n - 1.0);
        let stride = elements(&input.shape[i + 1..]);
        let frac = if linear { src.fract() as f32 } else { (src.fract() >= 0.5) as u8 as f32 };
        [(src.floor() as usize * stride, 1.0 - frac), (src.ceil() as usize * stride, frac)]
    });
    let at = |i, j| input.data.scalar(base + i + j) as f32;
    (at(a.0, c.0) * c.1 + at(a.0, d.0) * d.1) * a.1 +
        (at(b.0, c.0) * c.1 + at(b.0, d.0) * d.1) * b.1
}

fn extended(kind: WebNnOpKind, options: &Opt, args: &[Arg<'_>], desc: &WebNnTensorDesc, cancel: &CancelToken)
    -> Result<Data> {
    use WebNnDtype::*;
    let x = &args[0];
    let out = &desc.shape;
    let count = elements(out);
    match options {
        Opt::Reduce { axes, .. } => return reduce(kind, x, axes, count, cancel),
        Opt::Pool { .. } => return pool(kind, x, out, options, cancel),
        _ if kind == Reshape => return Ok(x.data.clone()),
        _ => {}
    }
    let mut floats = Vec::new();
    let mut bytes = Vec::new();
    if desc.dtype == Float32 { floats.reserve(count) } else { bytes.reserve(desc.byte_len()? as usize) }
    for i in 0..count {
        if i % 1024 == 0 { cancel.check().map_err(error)? }
        let read = |arg: usize| {
            let v = &args[arg];
            v.data.scalar(broadcast_index(i, out, v.shape)) as f32
        };
        let value = match (kind, options) {
            (Cast, _) => x.data.scalar(i),
            (Add, _) => (read(0) + read(1)) as f64,
            (Sub, _) => (read(0) - read(1)) as f64,
            (Mul, _) => (read(0) * read(1)) as f64,
            (Div, _) => (read(0) / read(1)) as f64,
            (Pow, _) => read(0).powf(read(1)) as f64,
            (Exp, _) => read(0).exp() as f64,
            (Log, _) => read(0).ln() as f64,
            (Sqrt, _) => read(0).sqrt() as f64,
            (Abs, _) => read(0).abs() as f64,
            (Neg, _) => -x.data.scalar(i),
            (Clamp, Opt::Clamp { min, max }) => read(0).clamp(*min, *max) as f64,
            (Where, _) => if read(0) != 0.0 { read(1) as f64 } else { read(2) as f64 },
            (QuantizeLinear | DequantizeLinear, _) => {
                let scale = read(1);
                if !scale.is_finite() || scale <= 0.0 { return Err(InvalidGraph) }
                if kind == QuantizeLinear {
                    ((read(0) / scale).round_ties_even() + read(2)) as f64
                } else { ((read(0) - read(2)) * scale) as f64 }
            }
            (BatchNormalization, Opt::Normalization { axes, epsilon }) => {
                let axis = axes[0] as usize;
                let c = i / elements(&out[axis + 1..]) % out[axis] as usize;
                let scale = args.get(3).map_or(1., |v| v.data.scalar(c) as f32);
                let bias = args.get(4).map_or(0., |v| v.data.scalar(c) as f32);
                let mean = args[1].data.scalar(c) as f32;
                let variance = args[2].data.scalar(c) as f32;
                ((read(0) - mean) / (variance + epsilon).sqrt() * scale + bias) as f64
            }
            (Slice, Opt::Slice { starts, strides, .. }) => {
                let mut offset = 0;
                for (j, &n) in out.iter().enumerate() {
                    let pos = i / elements(&out[j + 1..]) % n as usize;
                    offset = offset * x.shape[j] as usize + starts[j] as usize + pos * strides[j] as usize;
                }
                x.data.scalar(offset)
            }
            (Gather, Opt::Axis(axis)) => {
                let axis = *axis as usize;
                let stride = elements(&x.shape[axis + 1..]);
                let len = elements(args[1].shape);
                let width = i64::from(x.shape[axis]);
                let index = args[1].data.scalar(i / stride % len) as i64;
                let index = if index < 0 { (width + index).max(0) } else { index.min(width - 1) };
                let row = i / stride / len * width as usize + index as usize;
                x.data.scalar(row * stride + i % stride)
            }
            (Resample2d, Opt::Resample { axes, linear }) => resample(i, x, out, *axes, *linear) as f64,
            (Gemm, Opt::Gemm { alpha, beta, transpose_a, transpose_b }) => {
                let n = out[1] as usize;
                let k = x.shape[usize::from(!transpose_a)] as usize;
                let mut acc = 0.;
                for j in 0..k {
                    let left = if *transpose_a { j * out[0] as usize + i / n } else { i / n * k + j };
                    let right = if *transpose_b { i % n * k + j } else { j * n + i % n };
                    acc += x.data.scalar(left) as f32 * args[1].data.scalar(right) as f32;
                }
                let bias = if args.len() == 3 { read(2) } else { 0. };
                (alpha * acc + beta * bias) as f64
            }
            _ => return Err(NotSupported),
        };
        match desc.dtype {
            Float32 => floats.push(value as f32),
            Uint8 => bytes.push(value as u8),
            Int8 => bytes.push(value as i8 as u8),
            Int32 => bytes.extend((value as i32).to_le_bytes()),
            Uint32 => bytes.extend((value as u32).to_le_bytes()),
            Float16 => return Err(NotSupported),
        }
    }
    Ok(if desc.dtype == Float32 { Data::Float(floats.into()) } else { Data::Packed(desc.dtype, bytes.into()) })
}

#[cfg(all(feature = "coreml", target_os = "macos"))]
mod coreml {
    use makepad_ai_accel::*;
    use makepad_ai_coreml::CoreMlBackend;
    use makepad_web_types::ai::WebNnDispatchStats;
    use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf, sync::atomic::{AtomicU64, Ordering}};

    /// The compiled artifact belongs to this plan. Only the canonical graph
    /// crosses workers. Core ML objects and bound arrays stay on the caller.
    pub(super) struct Program {
        graph: NeuralGraph,
        cache: PathBuf,
    }

    impl Program {
        pub fn new(graph: NeuralGraph) -> AccelResult<Self> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir();
            loop {
                let serial = NEXT.fetch_add(1, Ordering::Relaxed);
                let cache = root.join(format!("webnn-{}-{serial}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&cache) {
                    Ok(()) => return Ok(Self { graph, cache }),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(_) => return Err(AccelError::InvalidResource),
                }
            }
        }

        pub fn run(&self, inputs: &[Tensor], cancel: &CancelToken, stats: &mut WebNnDispatchStats)
            -> AccelResult<Vec<Tensor>> {
            let mut backend = CoreMlBackend::new(&self.cache, Default::default())?;
            let plan = backend.compile(&self.graph, Weights::new([0; 32], Vec::new()))?;
            cancel.check()?;
            let mut bindings = OwnedBindings {
                compiled: plan.clone(), inputs: Vec::new(), outputs: Vec::new(), states: Vec::new(),
                reset_state: false, wait_for: Vec::new(), class: WorkloadClass::BackgroundAi,
            };
            for (spec, input) in plan.signature().inputs.iter().zip(inputs) {
                let view = backend.allocate(spec, AccessMode::ReadOnly)?;
                backend.write_f32(&view, &input.data)?;
                stats.device_alloc_bytes += spec.required_bytes()? as u64;
                stats.host_copied_bytes += spec.required_bytes()? as u64;
                bindings.inputs.push(view);
            }
            for spec in &plan.signature().outputs {
                bindings.outputs.push(backend.allocate(spec, AccessMode::ReadWrite)?);
                stats.device_alloc_bytes += spec.required_bytes()? as u64;
            }
            let fence = match backend.enqueue(bindings.clone(), cancel.clone()) {
                SubmitOutcome::Accepted(fence) => fence,
                SubmitOutcome::Cancelled => return Err(AccelError::Cancelled),
                _ => return Err(AccelError::DeviceLost),
            };
            let state = backend.fence_state(fence)?;
            backend.release_fence(fence)?;
            cancel.check()?;
            if state != FenceState::Completed { return Err(AccelError::DeviceLost) }
            let mut results = Vec::new();
            for view in &bindings.outputs {
                let values = backend.read_f32(view)?;
                stats.host_copied_bytes += view.spec().required_bytes()? as u64;
                results.push(Tensor::new(view.spec().shape.clone(), values)?);
            }
            for view in bindings.inputs.into_iter().chain(bindings.outputs) { backend.free(view)? }
            backend.destroy(plan)?;
            stats.backend_tier = 0;
            Ok(results)
        }
    }

    impl Drop for Program {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.cache);
        }
    }
}
