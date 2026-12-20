//! Relocatable plan identity. The host supplies its content digest function,
//! so the accelerator core need not depend on a loader or a crypto runtime.
//! Persist canonical bytes, never Rust's Hash output, native descriptors or
//! resource handles. An adapter must verify the whole key on a cache hit.
use crate::{AccelResult, BackendId, ConvAxis, GraphSignature, NeuralGraph, Op, StorageEncoding,
    TensorSpec, Weights};
use alloc::vec::Vec;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CacheTarget {
    pub backend: BackendId,
    pub compiler_abi: u64,
    pub driver_abi: u64,
    pub device_revision: u64,
    pub firmware_compat: u64,
    /// Digest of all target-specific lowering options, including packing and tiling.
    pub lowering_options: [u8; 32],
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CacheKey {
    pub graph_hash: [u8; 32],
    pub weight_hash: [u8; 32],
    pub signature: GraphSignature,
    pub target: CacheTarget,
}

impl CacheKey {
    pub fn new(graph: &NeuralGraph, weights: &Weights, target: CacheTarget,
        digest: impl FnOnce(&[u8]) -> [u8; 32]) -> AccelResult<Self> {
        let signature = graph.validate()?;
        weights.validate(&signature.weights)?;
        let mut bytes = Encoding(b"graph-v1".to_vec());
        bytes.signature(&signature);
        bytes.number(graph.nodes.len());
        for node in &graph.nodes {
            bytes.op(&node.op);
            bytes.number(node.inputs.len());
            for id in &node.inputs { bytes.number(id.0) }
        }
        for id in &graph.outputs { bytes.number(id.0) }
        Ok(Self { graph_hash: digest(&bytes.0), weight_hash: weights.hash(), signature, target })
    }

    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut bytes = Encoding(b"plan-v1".to_vec());
        bytes.0.extend(self.graph_hash);
        bytes.0.extend(self.weight_hash);
        bytes.0.push(self.target.backend as u8);
        for field in [self.target.compiler_abi, self.target.driver_abi, self.target.device_revision,
            self.target.firmware_compat] {
            bytes.0.extend(field.to_le_bytes());
        }
        bytes.0.extend(self.target.lowering_options);
        bytes.signature(&self.signature);
        bytes.0
    }
}

// V1 uses little-endian u64 dimensions and declaration order for the fieldless
// backend and precision enums. Bump both versions if these assignments change.
struct Encoding(Vec<u8>);

impl Encoding {
    fn number(&mut self, n: usize) { self.0.extend((n as u64).to_le_bytes()) }

    fn dims(&mut self, dims: &[usize]) {
        self.number(dims.len());
        for &n in dims { self.number(n) }
    }

    fn storage(&mut self, storage: StorageEncoding) {
        use StorageEncoding::*;
        let tag = match storage {
            F32 => 0, F16 => 1, Bf16 => 2, F8E4M3 => 3, F8E5M2 => 4,
            I8 => 5, U8 => 6, I32 => 7, U32 => 8,
            Packed { format, elements, bytes, alignment } => {
                self.0.push(9);
                for n in [format, elements, bytes, alignment] { self.0.extend(n.to_le_bytes()) }
                return;
            }
        };
        self.0.push(tag);
    }

    fn specs(&mut self, specs: &[TensorSpec]) {
        self.number(specs.len());
        for spec in specs {
            self.dims(&spec.shape);
            self.storage(spec.encoding);
            self.dims(&spec.layout.strides);
            if let Some(block) = spec.layout.channel_block {
                self.0.push(1);
                self.number(block.axis);
                self.number(block.lanes);
            } else {
                self.0.push(0);
            }
        }
    }

    fn signature(&mut self, sig: &GraphSignature) {
        self.specs(&sig.inputs);
        self.specs(&sig.weights);
        self.specs(&sig.states);
        self.specs(&sig.outputs);
        let p = sig.precision;
        self.0.extend([p.compute as u8, p.accumulate as u8, p.reduce as u8]);
    }

    fn axis(&mut self, axis: ConvAxis) {
        for n in [axis.stride, axis.dilation, axis.pad_before, axis.pad_after] { self.number(n) }
    }

    fn op(&mut self, op: &Op) {
        use Op::*;
        match op {
            Conv1d { axis, groups } => {
                self.0.push(0);
                self.axis(*axis);
                self.number(*groups);
            }
            Conv2d { axes, groups } => {
                self.0.push(1);
                for axis in axes { self.axis(*axis) }
                self.number(*groups);
            }
            Conv1x1 => self.0.push(2),
            MatMul => self.0.push(3),
            Add => self.0.push(4),
            Mul => self.0.push(5),
            Sub => self.0.push(6),
            BiasAdd => self.0.push(7),
            Gelu => self.0.push(8),
            Silu => self.0.push(9),
            Relu => self.0.push(10),
            Sigmoid => self.0.push(11),
            Tanh => self.0.push(12),
            LayerNorm { epsilon } | RmsNorm { epsilon } => {
                self.0.push(if matches!(op, LayerNorm { .. }) { 13 } else { 14 });
                self.0.extend(epsilon.to_le_bytes());
            }
            Softmax => self.0.push(15),
            Attention(a) => {
                self.0.extend([16, a.causal as u8, a.padding_mask as u8, a.valid_lengths as u8]);
                self.number(a.heads);
            }
            Reshape(dims) => { self.0.push(17); self.dims(dims) }
            Transpose(axes) => { self.0.push(18); self.dims(axes) }
            Slice { axis, start, end } => {
                self.0.push(19);
                self.number(*axis);
                self.number(*start);
                self.number(*end);
            }
            Concat { axis } => { self.0.push(20); self.number(*axis) }
            Cast(to) => { self.0.push(21); self.storage(*to) }
            StateRead(slot) => { self.0.push(22); self.number(*slot) }
            StateWrite(slot) => { self.0.push(23); self.number(*slot) }
        }
    }
}
