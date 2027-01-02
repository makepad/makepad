use std::collections::{BTreeMap, BTreeSet};

use crate::context::Context;
use crate::core::{ggml_pad, GGML_MEM_ALIGN, GGML_SCALE_FLAG_ALIGN_CORNERS};
use crate::graph::{Graph, NodeId};
use crate::op::Op;
use crate::tensor::{
    ggml_blck_size_for_type, ggml_type_size_for_type, BufferUsage, Tensor, TensorId, TensorType,
};

use crate::metal_selector::FC_SSM_CONV;
use crate::metal_selector::{build_graph_plan, MetalGraphPlan, MetalGraphNodePlan, MetalStageKind};
use makepad_ai_metal::splash_library::{
    dispatch_splash_metal, splash_mode, SplashMetalArgs, SplashMetalLibrary, SplashOpMode,
};
use std::cell::RefCell;
use makepad_ai_metal::{
    BufferStorageMode, FunctionConstantValue, MetalBuffer, MetalBufferBindingRef, MetalDeviceFeatures,
    MetalPipeline, MetalRuntime, MetalSize,
};

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsMulMm {
    ne00: i32,
    ne02: i32,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne12: i32,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    ne0: i32,
    ne1: i32,
    r2: i16,
    r3: i16,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsMulMv {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne10: i32,
    ne11: i32,
    ne12: i32,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    ne0: i32,
    ne1: i32,
    nr0: i32,
    r2: i16,
    r3: i16,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsMulMvExt {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne10: i32,
    ne11: i32,
    ne12: i32,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    ne0: i32,
    ne1: i32,
    r2: i16,
    r3: i16,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsCpy {
    nk0: i64,
    ne00: i64,
    ne01: i64,
    ne02: i64,
    ne03: i64,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i64,
    ne1: i64,
    ne2: i64,
    ne3: i64,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsRepeat {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsCumsumBlk {
    ne00: i64,
    ne01: i64,
    ne02: i64,
    ne03: i64,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    net0: i64,
    net1: i64,
    net2: i64,
    net3: i64,
    nbt0: u64,
    nbt1: u64,
    nbt2: u64,
    nbt3: u64,
    outb: bool,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsCumsumAdd {
    ne00: i64,
    ne01: i64,
    ne02: i64,
    ne03: i64,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    net0: i64,
    net1: i64,
    net2: i64,
    net3: i64,
    nbt0: u64,
    nbt1: u64,
    nbt2: u64,
    nbt3: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsSolveTri {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne10: i32,
    ne11: i32,
    ne12: i32,
    ne13: i32,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsDiag {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsPad {
    ne00: i64,
    ne01: i64,
    ne02: i64,
    ne03: i64,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i64,
    ne1: i64,
    ne2: i64,
    ne3: i64,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsTri {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsBin {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne10: i32,
    ne11: i32,
    ne12: i32,
    ne13: i32,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
    offs: u64,
    o1: [u64; 8],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsAddId {
    ne0: i64,
    ne1: i64,
    nb01: u64,
    nb02: u64,
    nb11: u64,
    nb21: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsConcat {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne10: i32,
    ne11: i32,
    ne12: i32,
    ne13: i32,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
    dim: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsUnary {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
    slope: f32,
    scale: f32,
    bias: f32,
    val: f32,
    min: f32,
    max: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsGlu {
    ne00: i32,
    nb01: u64,
    ne10: i32,
    nb11: u64,
    ne0: i32,
    nb1: u64,
    i00: i32,
    i10: i32,
    alpha: f32,
    limit: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsSumRows {
    ne00: i64,
    ne01: i64,
    ne02: i64,
    ne03: i64,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i64,
    ne1: i64,
    ne2: i64,
    ne3: i64,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsSoftMax {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne11: i32,
    ne12: i32,
    ne13: i32,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
    scale: f32,
    max_bias: f32,
    m0: f32,
    m1: f32,
    n_head_log2: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsL2Norm {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
    eps: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsGroupNorm {
    ne00: i64,
    ne01: i64,
    ne02: i64,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    ngrp: i32,
    eps: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsNorm {
    ne00: i32,
    ne00_t: i32,
    nb1: u64,
    nb2: u64,
    nb3: u64,
    eps: f32,
    nef1: [i32; 3],
    nef2: [i32; 3],
    nef3: [i32; 3],
    nbf1: [u64; 3],
    nbf2: [u64; 3],
    nbf3: [u64; 3],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsGetRows {
    ne00t: i32,
    ne00: i32,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne10: i32,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsSetRows {
    nk0: i32,
    ne01: i32,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne11: i32,
    ne12: i32,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsRope {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
    n_past: i32,
    n_dims: i32,
    n_ctx_orig: i32,
    freq_base: f32,
    freq_scale: f32,
    ext_factor: f32,
    attn_factor: f32,
    beta_fast: f32,
    beta_slow: f32,
    sect_0: i32,
    sect_1: i32,
    sect_2: i32,
    sect_3: i32,
    src2: bool,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsFlashAttnExtPad {
    ne11: i32,
    ne_12_2: i32,
    ne_12_3: i32,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    nb21: u64,
    nb22: u64,
    nb23: u64,
    ne31: i32,
    ne32: i32,
    ne33: i32,
    nb31: u64,
    nb32: u64,
    nb33: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsFlashAttnExtBlk {
    ne01: i32,
    ne30: i32,
    ne31: i32,
    ne32: i32,
    ne33: i32,
    nb31: u64,
    nb32: u64,
    nb33: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsFlashAttnExt {
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne11: i32,
    ne_12_2: i32,
    ne_12_3: i32,
    ns10: i32,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    ns20: i32,
    nb21: u64,
    nb22: u64,
    nb23: u64,
    ne31: i32,
    ne32: i32,
    ne33: i32,
    nb31: u64,
    nb32: u64,
    nb33: u64,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    scale: f32,
    max_bias: f32,
    m0: f32,
    m1: f32,
    n_head_log2: i32,
    logit_softcap: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsFlashAttnExtVec {
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne11: i32,
    ne_12_2: i32,
    ne_12_3: i32,
    ns10: i32,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    ns20: i32,
    nb21: u64,
    nb22: u64,
    nb23: u64,
    ne31: i32,
    ne32: i32,
    ne33: i32,
    nb31: u64,
    nb32: u64,
    nb33: u64,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    scale: f32,
    max_bias: f32,
    m0: f32,
    m1: f32,
    n_head_log2: i32,
    logit_softcap: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsFlashAttnExtVecReduce {
    nrows: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsSsmConv {
    ne00: i64,
    ne01: i64,
    ne02: i64,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    ne10: i64,
    ne11: i64,
    nb10: u64,
    nb11: u64,
    ne0: i64,
    ne1: i64,
    ne2: i64,
    nb0: u64,
    nb1: u64,
    nb2: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsConvTranspose2d {
    ic: i32,
    ih: i32,
    iw: i32,
    kh: i32,
    kw: i32,
    oc: i32,
    s0: i32,
    nb0: u64,
    nb1: u64,
    nb2: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsConv2d {
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
    iw: i32,
    ih: i32,
    kw: i32,
    kh: i32,
    ic: i32,
    oc: i32,
    ow: i32,
    oh: i32,
    n: i32,
    s0: i32,
    s1: i32,
    p0: i32,
    p1: i32,
    d0: i32,
    d1: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsIm2col {
    ofs0: u64,
    ofs1: u64,
    iw: i32,
    ih: i32,
    chw: i32,
    s0: i32,
    s1: i32,
    p0: i32,
    p1: i32,
    d0: i32,
    d1: i32,
    n: i32,
    kh: i32,
    kw: i32,
    khw: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsUpscale {
    ne00: i64,
    ne01: i64,
    ne02: i64,
    ne03: i64,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i64,
    ne1: i64,
    ne2: i64,
    ne3: i64,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
    sf0: f32,
    sf1: f32,
    sf2: f32,
    sf3: f32,
    poffs: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsTimestepEmbedding {
    nb1: u64,
    dim: i32,
    max_period: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsMulMmIdMap0 {
    ne02: i32,
    ne10: i32,
    ne11: i32,
    nb11: u64,
    nb12: u64,
    ne21: i32,
    ne20: i32,
    nb21: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsMulMmId {
    ne00: i32,
    ne02: i32,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne11: i32,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    ne20: i32,
    ne21: i32,
    ne0: i32,
    ne1: i32,
    r2: i16,
    r3: i16,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsMulMvId {
    nei0: i32,
    nei1: i32,
    nbi1: u64,
    ne00: i32,
    ne01: i32,
    ne02: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    ne10: i32,
    ne11: i32,
    ne12: i32,
    ne13: i32,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    ne0: i32,
    ne1: i32,
    nb1: u64,
    nr0: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsGatedDeltaNet {
    ne00: i32,
    ne01: i32,
    ne02: i32,
    ne03: i32,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne10: i32,
    ne11: i32,
    ne12: i32,
    ne13: i32,
    nb10: u64,
    nb11: u64,
    nb12: u64,
    nb13: u64,
    ne20: i32,
    ne21: i32,
    ne22: i32,
    ne23: i32,
    nb20: u64,
    nb21: u64,
    nb22: u64,
    nb23: u64,
    ns02: i32,
    ns12: i32,
    ns22: i32,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    nb0: u64,
    nb1: u64,
    nb2: u64,
    nb3: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsArgsort {
    ne00: i64,
    ne01: i64,
    ne02: i64,
    ne03: i64,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    top_k: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KArgsArgsortMerge {
    ne00: i64,
    ne01: i64,
    ne02: i64,
    ne03: i64,
    nb00: u64,
    nb01: u64,
    nb02: u64,
    nb03: u64,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    top_k: i32,
    len: i32,
}

const FC_FLASH_ATTN_EXT_PAD: i32 = 100;
const OP_FLASH_ATTN_EXT_NQPSG: i32 = 8;
const OP_FLASH_ATTN_EXT_NCPSG: i32 = 64;
const OP_FLASH_ATTN_EXT_VEC_NQPSG: i32 = 1;
const OP_FLASH_ATTN_EXT_VEC_NCPSG: i32 = 32;

#[derive(Clone, Copy, Debug)]
pub struct MetalGraphTensorWrite<'a> {
    pub tensor_id: TensorId,
    pub bytes: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
pub struct MetalGraphTensorBufferCopy<'a> {
    pub tensor_id: TensorId,
    pub source_buffer: &'a makepad_ai_metal::MetalBuffer,
    pub source_offset_bytes: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetalTensorBinding {
    pub tensor_id: TensorId,
    pub usage: BufferUsage,
    pub offset_bytes: usize,
    pub size_bytes: usize,
    pub is_view: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetalPreparedStage {
    pub kind: MetalStageKind,
    pub descriptor: makepad_ai_metal::MetalPipelineDescriptor,
    pub c4: bool,
    pub cnt: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetalPreparedNode {
    pub node_id: NodeId,
    pub tail_offset_bytes: usize,
    pub stages: Vec<MetalPreparedStage>,
    pub fuse_src_ids: Vec<NodeId>,
    pub output_id: NodeId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetalPreparedGraph {
    pub features: MetalDeviceFeatures,
    pub nodes: Vec<MetalPreparedNode>,
    pub bindings: BTreeMap<TensorId, MetalTensorBinding>,
    pub main_buffer_size: usize,
    pub tail_buffer_size: usize,
    /// Storage roots whose range the reuse planner recycled mid-graph. Their
    /// bytes (and any view into them) are not readable after execute.
    pub reclaimed: BTreeSet<TensorId>,
}

#[derive(Clone, Debug)]
pub struct MetalCompiledStage {
    pub kind: MetalStageKind,
    pub descriptor: makepad_ai_metal::MetalPipelineDescriptor,
    pub pipeline: MetalPipeline,
    pub c4: bool,
    pub cnt: bool,
}

#[derive(Clone, Debug)]
pub struct MetalCompiledNode {
    pub node_id: NodeId,
    pub tail_offset_bytes: usize,
    pub stages: Vec<MetalCompiledStage>,
    pub fuse_src_ids: Vec<NodeId>,
    pub output_id: NodeId,
}

#[derive(Clone, Debug)]
pub struct MetalCompiledGraph {
    pub features: MetalDeviceFeatures,
    pub nodes: Vec<MetalCompiledNode>,
    pub bindings: BTreeMap<TensorId, MetalTensorBinding>,
    pub main_buffer_size: usize,
    pub tail_buffer_size: usize,
    pub main_buffer: makepad_ai_metal::MetalBuffer,
    pub tail_buffer: Option<MetalBuffer>,
    shared_tail: Option<MetalSharedTail>,
    /// Read-only weight buffer serving logical offsets [0, ro_split);
    /// offsets at or above ro_split resolve into main_buffer at
    /// offset - ro_split. ro_split == 0 (no ro_buffer) keeps today's
    /// single-buffer behavior.
    pub ro_buffer: Option<makepad_ai_metal::MetalBuffer>,
    pub ro_split: usize,
    /// Storage roots whose range the reuse planner recycled mid-graph.
    /// Readback of these (or views into them) errors instead of returning
    /// whichever tensor reused the slot.
    pub reclaimed: BTreeSet<TensorId>,
}

/// Buffers backing one logical context address space: an optional
/// read-only weight buffer covering [0, ro_split) plus the main (dirty)
/// buffer covering the rest.
#[derive(Clone, Debug)]
pub struct MetalContextBuffers {
    pub ro_buffer: Option<makepad_ai_metal::MetalBuffer>,
    pub ro_split: usize,
    pub main_buffer: makepad_ai_metal::MetalBuffer,
}

/// Staging for the rows of a host-side per-layer table. It is kept across
/// steps, and the graphs of one session, which run one at a time, share it.
#[derive(Clone, Debug, Default)]
pub(crate) struct PerLayerRows(pub(crate) std::rc::Rc<std::cell::RefCell<Vec<f32>>>);

/// What the compiled shapes of a session share: one grow-only tail buffer and
/// the host staging of per-layer rows.
#[derive(Clone, Debug, Default)]
pub struct MetalSharedTail {
    tail: std::rc::Rc<std::cell::RefCell<Option<MetalBuffer>>>,
    per_layer_rows: PerLayerRows,
}

impl MetalSharedTail {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn size_bytes(&self) -> usize {
        self.tail.borrow().as_ref().map_or(0, MetalBuffer::size_bytes)
    }

    pub(crate) fn needs_alloc(
        current: Option<(usize, BufferStorageMode)>,
        required_bytes: usize,
        storage: BufferStorageMode,
    ) -> bool {
        required_bytes > 0 && current.is_none_or(|(size, mode)| size < required_bytes || mode != storage)
    }

    pub(crate) fn ensure(
        &self, runtime: &MetalRuntime, required_bytes: usize, storage: BufferStorageMode,
    ) -> Result<(), String> {
        let mut slot = self.tail.borrow_mut();
        let current = slot.as_ref().map(|buffer| (buffer.size_bytes(), buffer.storage()));
        if Self::needs_alloc(current, required_bytes, storage) {
            if slot.is_some() {
                runtime.wait_idle()?;
            }
            let size = required_bytes.max(current.map_or(0, |(bytes, _)| bytes));
            *slot = Some(runtime.create_buffer(size, storage)?);
        }
        Ok(())
    }

    pub(crate) fn buffer(&self) -> Option<MetalBuffer> {
        self.tail.borrow().clone()
    }

    pub(crate) fn per_layer_rows(&self) -> PerLayerRows {
        self.per_layer_rows.clone()
    }
}

pub struct MetalGraphSession {
    runtime: MetalRuntime,
    compiled: MetalCompiledGraph,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MetalGraphExecution {
    pub outputs: BTreeMap<TensorId, Vec<u8>>,
}

pub fn prepare_graph(
    ctx: &Context,
    graph: &Graph,
    features: MetalDeviceFeatures,
) -> Result<MetalPreparedGraph, String> {
    prepare_graph_with_reuse_cooldown(ctx, graph, features, reuse_cooldown())
}

/// Choose the activation reuse delay for this graph without changing the
/// process-wide default. Zero reuses dead ranges at the next operation;
/// execution's buffer-range barriers order readers before a reused write.
pub fn prepare_graph_with_reuse_cooldown(
    ctx: &Context,
    graph: &Graph,
    features: MetalDeviceFeatures,
    reuse_delay: usize,
) -> Result<MetalPreparedGraph, String> {
    let graph_plan = build_graph_plan(ctx, graph, features)?;
    let (bindings, main_buffer_size, reclaimed) =
        collect_tensor_bindings(ctx, graph, &graph_plan, reuse_delay)?;
    let (offsets, tail_buffer_size) = layout_graph_tail(&graph_plan)?;
    let nodes = graph_plan.nodes.iter().zip(offsets)
        .map(|(plan, offset)| prepared_node_from_plan(plan, offset))
        .collect();

    Ok(MetalPreparedGraph {
        features,
        nodes,
        bindings,
        main_buffer_size,
        tail_buffer_size,
        reclaimed,
    })
}

pub(crate) fn layout_graph_tail(graph_plan: &MetalGraphPlan) -> Result<(Vec<usize>, usize), String> {
    let mut tail_cursor = 0usize;
    let mut offsets = Vec::with_capacity(graph_plan.nodes.len());
    for plan in &graph_plan.nodes {
        let tail_offset_bytes = if plan.program.resources.output_tail_bytes == 0 {
            0
        } else {
            ggml_pad(tail_cursor, GGML_MEM_ALIGN)
        };
        tail_cursor = tail_offset_bytes
            .checked_add(plan.program.resources.output_tail_bytes)
            .ok_or_else(|| "Metal graph tail offset overflow".to_string())?;
        offsets.push(tail_offset_bytes);
    }
    let tail_buffer_size = if graph_plan.total_output_tail_bytes == 0 {
        ggml_pad(tail_cursor, GGML_MEM_ALIGN)
    } else {
        ggml_pad(
            std::cmp::max(tail_cursor, graph_plan.total_output_tail_bytes),
            GGML_MEM_ALIGN,
        )
    };

    Ok((offsets, tail_buffer_size))
}

pub(crate) fn planned_tail_buffer_size(
    ctx: &Context, graph: &Graph, features: MetalDeviceFeatures,
) -> Result<usize, String> {
    let plan = build_graph_plan(ctx, graph, features)?;
    Ok(layout_graph_tail(&plan)?.1)
}

pub fn create_context_main_buffer(
    runtime: &MetalRuntime,
    ctx: &Context,
    storage: BufferStorageMode,
) -> Result<makepad_ai_metal::MetalBuffer, String> {
    // Two-region contexts: the CPU arena is only the dirty prefix. The
    // logical mem_size includes the mapped weight region and must not be
    // used as the Metal dirty-buffer length (that requested 32GiB).
    let len = if ctx.ro_split() != 0 {
        ctx.mem_buffer().len()
    } else {
        ctx.mem_size()
    };
    let main_bytes = collect_main_buffer_bytes(ctx, len)?;
    runtime.create_buffer_with_bytes(&main_bytes, storage)
}

/// Metal dirty buffer covering planned activations for a two-region
/// context. Sized to `dirty_size` (prepared.main_buffer_size - ro_split),
/// with the CPU dirty prefix (inputs / constants) copied in. Never wraps
/// a huge overcommitted CPU arena — that is what failed at 32GiB.
pub fn create_context_dirty_buffer(
    runtime: &MetalRuntime,
    ctx: &Context,
    dirty_size: usize,
    storage: BufferStorageMode,
) -> Result<makepad_ai_metal::MetalBuffer, String> {
    let dirty_size = dirty_size.max(1);
    let arena = ctx.mem_buffer();
    let used = if ctx.ro_split() != 0 {
        ctx.used_mem().saturating_sub(ctx.ro_split()).min(arena.len())
    } else {
        ctx.used_mem().min(arena.len())
    };
    if used > dirty_size {
        return Err(format!(
            "dirty prefix ({used}) exceeds planned Metal dirty buffer ({dirty_size})"
        ));
    }
    // Allocate the planned activation buffer and blit only the host
    // prefix (inputs / rope / ones). Do not materialize a host image of
    // the whole dirty region — that is how 10GB+ zeros showed up.
    let buffer = runtime.create_buffer(dirty_size, storage)?;
    if used > 0 {
        runtime.write_buffer(&buffer, 0, &arena[..used])?;
    }
    Ok(buffer)
}

fn os_page_size() -> usize {
    #[cfg(unix)]
    {
        extern "C" {
            fn getpagesize() -> i32;
        }
        let page = unsafe { getpagesize() };
        if page > 0 {
            return page as usize;
        }
    }
    16384
}

/// Zero-copy variant: on unified memory the context arena itself becomes
/// the shared GPU buffer (the copy path leaves every model resident twice
/// — CPU arena + GPU buffer). Falls back to the copying path when the
/// arena isn't page-aligned/page-sized (the GPU buffer is a byte-for-byte
/// image of the arena either way, so offsets are identical).
pub fn create_context_main_buffer_no_copy(
    runtime: &MetalRuntime,
    ctx: &Context,
    fallback_storage: BufferStorageMode,
) -> Result<makepad_ai_metal::MetalBuffer, String> {
    let arena = ctx.mem_buffer();
    let page = os_page_size();
    let aligned = !arena.is_empty()
        && (arena.as_ptr() as usize) % page == 0
        && arena.len() % page == 0
        && ctx.used_mem().saturating_sub(ctx.ro_split()) <= arena.len();
    if aligned {
        // Safety: the arena is page-aligned/page-sized (checked) and is
        // owned by the session that also owns the returned buffer.
        match unsafe { runtime.create_buffer_no_copy(arena) } {
            Ok(buffer) => return Ok(buffer),
            Err(err) => {
                eprintln!("metal: no-copy weight buffer failed ({err}); falling back to copy");
            }
        }
    }
    create_context_main_buffer(runtime, ctx, fallback_storage)
}

/// Read-only weight buffer for a two-region context: wraps the mapped
/// region zero-copy (file-backed pages stay clean). Ok(None) for
/// single-arena contexts. No copy fallback — the mapping is page-aligned
/// and page-multiple by construction, so a failure here is a real error.
pub fn create_context_ro_buffer(
    runtime: &MetalRuntime,
    ctx: &Context,
) -> Result<Option<makepad_ai_metal::MetalBuffer>, String> {
    let Some(region) = ctx.ro_region() else {
        return Ok(None);
    };
    let bytes = region.as_slice();
    let page = os_page_size();
    if bytes.is_empty() || (bytes.as_ptr() as usize) % page != 0 || bytes.len() % page != 0 {
        return Err(format!(
            "mapped weight region is not page-aligned/page-multiple (len {})",
            bytes.len()
        ));
    }
    // Safety: the region is page-aligned/page-multiple (checked) and is
    // kept alive by the context (Arc) that also outlives the buffer's
    // owner in every call path.
    unsafe { runtime.create_buffer_no_copy(bytes) }
        .map(Some)
        .map_err(|err| format!("metal: no-copy mapped weight buffer failed: {err}"))
}

fn compile_prepared_graph_from_buffers(
    runtime: &MetalRuntime,
    prepared: &MetalPreparedGraph,
    main_buffer: makepad_ai_metal::MetalBuffer,
    tail_buffer: Option<makepad_ai_metal::MetalBuffer>,
    ro_buffer: Option<makepad_ai_metal::MetalBuffer>,
    ro_split: usize,
) -> Result<MetalCompiledGraph, String> {
    let ro_split = if ro_buffer.is_some() { ro_split } else { 0 };
    if let Some(ro_buffer) = &ro_buffer {
        if ro_buffer.size_bytes() < ro_split {
            return Err(format!(
                "read-only Metal weight buffer is too small: got {}, need at least {}",
                ro_buffer.size_bytes(),
                ro_split
            ));
        }
    }
    let logical_size = ro_split
        .checked_add(main_buffer.size_bytes())
        .ok_or_else(|| "Metal buffer logical size overflow".to_string())?;
    if logical_size < prepared.main_buffer_size {
        return Err(format!(
            "shared Metal main buffer is too small: got {}, need at least {}",
            logical_size, prepared.main_buffer_size
        ));
    }

    if let Some(buffer) = &tail_buffer {
        if buffer.size_bytes() < prepared.tail_buffer_size {
            return Err(format!(
                "shared Metal tail buffer is too small: got {}, need at least {}",
                buffer.size_bytes(),
                prepared.tail_buffer_size
            ));
        }
    }

    let mut nodes = Vec::with_capacity(prepared.nodes.len());
    for node in &prepared.nodes {
        let mut stages = Vec::with_capacity(node.stages.len());
        for stage in &node.stages {
            let pipeline = runtime.get_or_compile_pipeline(&stage.descriptor)?;
            stages.push(MetalCompiledStage {
                kind: stage.kind,
                descriptor: stage.descriptor.clone(),
                pipeline,
                c4: stage.c4,
                cnt: stage.cnt,
            });
        }
        nodes.push(MetalCompiledNode {
            node_id: node.node_id,
            tail_offset_bytes: node.tail_offset_bytes,
            stages,
            fuse_src_ids: node.fuse_src_ids.clone(),
            output_id: node.output_id,
        });
    }

    Ok(MetalCompiledGraph {
        features: prepared.features,
        nodes,
        bindings: prepared.bindings.clone(),
        main_buffer_size: prepared.main_buffer_size,
        tail_buffer_size: prepared.tail_buffer_size,
        main_buffer,
        tail_buffer,
        shared_tail: None,
        ro_buffer,
        ro_split,
        reclaimed: prepared.reclaimed.clone(),
    })
}

pub fn compile_prepared_graph(
    runtime: &MetalRuntime,
    ctx: &Context,
    prepared: &MetalPreparedGraph,
    main_storage: BufferStorageMode,
    tail_storage: BufferStorageMode,
) -> Result<MetalCompiledGraph, String> {
    let main_buffer = create_main_buffer(runtime, ctx, prepared.main_buffer_size, main_storage)?;
    let tail_buffer = if prepared.tail_buffer_size > 0 {
        Some(runtime.create_buffer(prepared.tail_buffer_size, tail_storage)?)
    } else {
        None
    };

    compile_prepared_graph_from_buffers(runtime, prepared, main_buffer, tail_buffer, None, 0)
}

pub fn compile_prepared_graph_with_main_buffer(
    runtime: &MetalRuntime,
    prepared: &MetalPreparedGraph,
    main_buffer: &makepad_ai_metal::MetalBuffer,
    tail_storage: BufferStorageMode,
) -> Result<MetalCompiledGraph, String> {
    let tail_buffer = if prepared.tail_buffer_size > 0 {
        Some(runtime.create_buffer(prepared.tail_buffer_size, tail_storage)?)
    } else {
        None
    };
    compile_prepared_graph_from_buffers(runtime, prepared, main_buffer.clone(), tail_buffer, None, 0)
}

pub fn compile_prepared_graph_with_context_buffers(
    runtime: &MetalRuntime,
    prepared: &MetalPreparedGraph,
    buffers: &MetalContextBuffers,
    tail_storage: BufferStorageMode,
) -> Result<MetalCompiledGraph, String> {
    let tail_buffer = if prepared.tail_buffer_size > 0 {
        Some(runtime.create_buffer(prepared.tail_buffer_size, tail_storage)?)
    } else {
        None
    };
    compile_prepared_graph_from_buffers(
        runtime,
        prepared,
        buffers.main_buffer.clone(),
        tail_buffer,
        buffers.ro_buffer.clone(),
        buffers.ro_split,
    )
}

pub(crate) fn compile_prepared_graph_with_context_buffers_and_shared_tail(
    runtime: &MetalRuntime,
    prepared: &MetalPreparedGraph,
    buffers: &MetalContextBuffers,
    shared_tail: &MetalSharedTail,
    tail_storage: BufferStorageMode,
) -> Result<MetalCompiledGraph, String> {
    shared_tail.ensure(runtime, prepared.tail_buffer_size, tail_storage)?;
    let mut compiled = compile_prepared_graph_from_buffers(
        runtime, prepared, buffers.main_buffer.clone(), None, buffers.ro_buffer.clone(), buffers.ro_split,
    )?;
    compiled.shared_tail = Some(shared_tail.clone());
    Ok(compiled)
}

pub fn compile_graph_session(
    ctx: &Context,
    prepared: &MetalPreparedGraph,
    main_storage: BufferStorageMode,
    tail_storage: BufferStorageMode,
) -> Result<MetalGraphSession, String> {
    let runtime = MetalRuntime::new()?;
    MetalGraphSession::from_runtime(runtime, ctx, prepared, main_storage, tail_storage)
}

impl MetalGraphSession {
    pub fn from_runtime(
        runtime: MetalRuntime,
        ctx: &Context,
        prepared: &MetalPreparedGraph,
        main_storage: BufferStorageMode,
        tail_storage: BufferStorageMode,
    ) -> Result<Self, String> {
        // Mapped GGUF weights live in a two-region context. Bind the file
        // mapping no-copy (llama decode) and allocate a dirty Metal buffer
        // sized to the *planned* activation peak — not the CPU dirty arena
        // (which either is too small, or was grown to 32GiB and rejected).
        if ctx.ro_split() != 0 {
            let ro_buffer = create_context_ro_buffer(&runtime, ctx)?;
            let ro_split = if ro_buffer.is_some() {
                ctx.ro_split()
            } else {
                0
            };
            let dirty_needed = prepared
                .main_buffer_size
                .saturating_sub(ro_split)
                .max(1);
            eprintln!(
                "metal: two-region session ro_split={} dirty_needed={} dirty_used={} arena={} cooldown={}",
                ro_split,
                dirty_needed,
                ctx.used_mem().saturating_sub(ctx.ro_split()),
                ctx.mem_buffer().len(),
                reuse_cooldown()
            );
            let main_buffer =
                create_context_dirty_buffer(&runtime, ctx, dirty_needed, main_storage)?;
            let buffers = MetalContextBuffers {
                ro_buffer,
                ro_split,
                main_buffer,
            };
            return Self::from_runtime_with_context_buffers(
                runtime,
                prepared,
                &buffers,
                tail_storage,
            );
        }
        let compiled = compile_prepared_graph(&runtime, ctx, prepared, main_storage, tail_storage)?;
        Ok(Self { runtime, compiled })
    }

    pub fn from_runtime_with_main_buffer(
        runtime: MetalRuntime,
        prepared: &MetalPreparedGraph,
        main_buffer: &makepad_ai_metal::MetalBuffer,
        tail_storage: BufferStorageMode,
    ) -> Result<Self, String> {
        let compiled =
            compile_prepared_graph_with_main_buffer(&runtime, prepared, main_buffer, tail_storage)?;
        Ok(Self { runtime, compiled })
    }

    pub fn from_runtime_with_context_buffers(
        runtime: MetalRuntime,
        prepared: &MetalPreparedGraph,
        buffers: &MetalContextBuffers,
        tail_storage: BufferStorageMode,
    ) -> Result<Self, String> {
        let compiled =
            compile_prepared_graph_with_context_buffers(&runtime, prepared, buffers, tail_storage)?;
        Ok(Self { runtime, compiled })
    }

    pub(crate) fn from_runtime_with_context_buffers_and_shared_tail(
        runtime: MetalRuntime, prepared: &MetalPreparedGraph, buffers: &MetalContextBuffers,
        shared_tail: &MetalSharedTail, tail_storage: BufferStorageMode,
    ) -> Result<Self, String> {
        let compiled = compile_prepared_graph_with_context_buffers_and_shared_tail(
            &runtime, prepared, buffers, shared_tail, tail_storage,
        )?;
        Ok(Self { runtime, compiled })
    }

    pub fn runtime(&self) -> &MetalRuntime {
        &self.runtime
    }

    pub fn compiled(&self) -> &MetalCompiledGraph {
        &self.compiled
    }

    pub fn execute(
        &self,
        ctx: &Context,
        inputs: &[MetalGraphTensorWrite<'_>],
        outputs: &[TensorId],
    ) -> Result<MetalGraphExecution, String> {
        execute_compiled_graph(&self.runtime, ctx, &self.compiled, inputs, outputs)
    }

    /// Profile consecutive portions of the SAME compiled graph and buffer
    /// plan. Endpoints must be compiled output ids in execution order, ending
    /// at the final node. Each callback receives completed wall/GPU seconds.
    /// This diagnostic waits at every endpoint; use execute for throughput.
    pub fn execute_profiled(
        &self,
        ctx: &Context,
        inputs: &[MetalGraphTensorWrite<'_>],
        outputs: &[TensorId],
        stage_ends: &[TensorId],
        on_stage: &mut dyn FnMut(TensorId, f64, f64),
    ) -> Result<MetalGraphExecution, String> {
        let mut ranges = Vec::with_capacity(stage_ends.len());
        let mut start = 0;
        for &end in stage_ends {
            let count = self.compiled.nodes[start..].iter()
                .position(|node| node.output_id == end)
                .ok_or_else(|| format!("profile endpoint {end} is not a compiled output in order"))? + 1;
            ranges.push((end, start..start + count));
            start += count;
        }
        if start != self.compiled.nodes.len() {
            return Err("profile endpoints must cover the entire compiled graph".to_string());
        }
        self.runtime.wait_idle()?;
        write_compiled_graph_inputs(&self.runtime, ctx, &self.compiled, inputs)?;
        // Input writes may submit blits. Retire those before the first
        // timing baseline so they are not charged to its compute nodes.
        self.runtime.wait_idle()?;
        for (end, range) in ranges {
            let before = self.runtime.counters().gpu_elapsed_ns;
            let began = std::time::Instant::now();
            self.runtime.begin_command_batch()?;
            if let Err(err) = execute_compiled_nodes(
                &self.runtime, ctx, &self.compiled, &self.compiled.nodes[range],
            ) {
                let _ = self.runtime.discard_command_batch();
                return Err(err);
            }
            self.runtime.end_command_batch()?;
            self.runtime.wait_idle()?;
            let gpu = self.runtime.counters().gpu_elapsed_ns.saturating_sub(before);
            on_stage(end, began.elapsed().as_secs_f64(), gpu as f64 * 1e-9);
        }
        read_compiled_graph_outputs(&self.runtime, ctx, &self.compiled, outputs)
    }
}

pub fn execute_compiled_graph(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    inputs: &[MetalGraphTensorWrite<'_>],
    outputs: &[TensorId],
) -> Result<MetalGraphExecution, String> {
    execute_compiled_graph_with_buffer_inputs(runtime, ctx, compiled, inputs, &[], outputs)
}

pub fn execute_compiled_graph_with_buffer_inputs(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    inputs: &[MetalGraphTensorWrite<'_>],
    buffer_inputs: &[MetalGraphTensorBufferCopy<'_>],
    outputs: &[TensorId],
) -> Result<MetalGraphExecution, String> {
    // Write host inputs while the GPU is idle (after the previous
    // execute's readback wait). A Shared memcpy inside an active batch
    // was invisible to later compute: Flux kept the step-0 packed
    // latents and only the timestep write appeared to change.
    write_compiled_graph_inputs(runtime, ctx, compiled, inputs)?;
    runtime.begin_command_batch()?;
    let execute_result =
        execute_compiled_graph_in_active_batch(runtime, ctx, compiled, &[], buffer_inputs);

    if let Err(err) = execute_result {
        let _ = runtime.discard_command_batch();
        return Err(err);
    }
    runtime.end_command_batch()?;
    read_compiled_graph_outputs(runtime, ctx, compiled, outputs)
}

fn write_compiled_graph_inputs(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    inputs: &[MetalGraphTensorWrite<'_>],
) -> Result<(), String> {
    for input in inputs {
        let binding = binding(compiled, input.tensor_id)?;
        let tensor = ctx
            .tensor(input.tensor_id)
            .ok_or_else(|| format!("input references invalid tensor {}", input.tensor_id))?;
        if input.bytes.len() != tensor.nbytes() {
            return Err(format!(
                "input '{}' byte length mismatch: got {}, expected {}",
                tensor.name().unwrap_or("<unnamed>"),
                input.bytes.len(),
                tensor.nbytes()
            ));
        }
        let offset_bytes = resolve_main_write_offset(compiled, binding.offset_bytes)?;
        runtime.write_buffer(&compiled.main_buffer, offset_bytes, input.bytes)?;
    }
    Ok(())
}

fn read_compiled_graph_outputs(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    outputs: &[TensorId],
) -> Result<MetalGraphExecution, String> {
    let mut execution = MetalGraphExecution::default();
    for &tensor_id in outputs {
        // Offsets were frozen at compile time; if the reuse planner recycled
        // this tensor's storage root mid-graph, its bytes are whichever
        // tensor took the slot — error instead of returning them.
        let mut root = tensor_id;
        while let Some(view_src) = ctx.tensor(root).and_then(|tensor| tensor.view_src) {
            root = view_src;
        }
        if compiled.reclaimed.contains(&root) {
            let name = ctx
                .tensor(tensor_id)
                .and_then(|tensor| tensor.name().map(str::to_string))
                .unwrap_or_else(|| "<unnamed>".to_string());
            return Err(format!(
                "output '{name}' (tensor {tensor_id}) was reclaimed by the buffer reuse \
                 planner before end of graph; add_leaf it before compiling to keep it \
                 readable after execute"
            ));
        }
        let binding = binding(compiled, tensor_id)?;
        let (buffer, offset_bytes) = resolve_buffer_offset(compiled, binding.offset_bytes);
        execution.outputs.insert(
            tensor_id,
            runtime.read_buffer_range(buffer, offset_bytes, binding.size_bytes)?,
        );
    }
    Ok(execution)
}

pub fn execute_compiled_graph_in_active_batch(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    inputs: &[MetalGraphTensorWrite<'_>],
    buffer_inputs: &[MetalGraphTensorBufferCopy<'_>],
) -> Result<(), String> {
    for input in inputs {
        let binding = binding(compiled, input.tensor_id)?;
        let tensor = ctx
            .tensor(input.tensor_id)
            .ok_or_else(|| format!("input references invalid tensor {}", input.tensor_id))?;
        if input.bytes.len() != tensor.nbytes() {
            return Err(format!(
                "input '{}' byte length mismatch: got {}, expected {}",
                tensor.name().unwrap_or("<unnamed>"),
                input.bytes.len(),
                tensor.nbytes()
            ));
        }
        let offset_bytes = resolve_main_write_offset(compiled, binding.offset_bytes)?;
        runtime.write_buffer(&compiled.main_buffer, offset_bytes, input.bytes)?;
    }
    for input in buffer_inputs {
        let binding = binding(compiled, input.tensor_id)?;
        let tensor = ctx
            .tensor(input.tensor_id)
            .ok_or_else(|| format!("input references invalid tensor {}", input.tensor_id))?;
        let offset_bytes = resolve_main_write_offset(compiled, binding.offset_bytes)?;
        runtime.copy_buffer_range(
            input.source_buffer,
            input.source_offset_bytes,
            &compiled.main_buffer,
            offset_bytes,
            tensor.nbytes(),
        )?;
    }

    execute_compiled_nodes(runtime, ctx, compiled, &compiled.nodes)
}

fn execute_compiled_nodes(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    nodes: &[MetalCompiledNode],
) -> Result<(), String> {
    // Official ggml_metal_op_concurrency / ggml_mem_ranges: barrier only when
    // this node's src/dst *buffer ranges* overlap a prior dst (or a prior src
    // if we write). Tensor-id RAW barriers serialize independent Flux streams.
    let mut live_ranges: Vec<MetalMemRange> = Vec::with_capacity(256);
    // Official n_cb=1: encode+submit the first max(64, 10%) nodes so the GPU
    // starts while the remaining ops are encoded.
    let n_main = nodes.len().div_ceil(10).max(64);
    for (op_i, node) in nodes.iter().enumerate() {
        let tensor = ctx
            .tensor(node.node_id)
            .ok_or_else(|| format!("compiled graph references invalid tensor {}", node.node_id))?;
        match node_range_status(compiled, ctx, tensor, node, &live_ranges) {
            NodeRangeStatus::Concurrent => {}
            NodeRangeStatus::MissingBind => {
                runtime.memory_barrier_buffers()?;
                live_ranges.clear();
            }
            NodeRangeStatus::Overlap { .. } => {
                runtime.memory_barrier_buffers()?;
                live_ranges.clear();
            }
        }
        execute_node(runtime, ctx, compiled, tensor, node)?;
        push_node_ranges(compiled, tensor, node, &mut live_ranges);
        if op_i + 1 == n_main && nodes.len() > n_main {
            runtime.submit_partial_command_batch()?;
            live_ranges.clear();
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct MetalMemRange {
    buf: u8,
    p0: usize,
    p1: usize,
    is_dst: bool,
    tensor_id: TensorId,
}

fn compiled_tensor_range(
    compiled: &MetalCompiledGraph,
    tensor_id: TensorId,
    is_dst: bool,
) -> Option<MetalMemRange> {
    let binding = compiled.bindings.get(&tensor_id)?;
    let on_ro = compiled.ro_split != 0 && binding.offset_bytes < compiled.ro_split;
    let (buf, off) = if on_ro {
        (1u8, binding.offset_bytes)
    } else {
        (
            0u8,
            binding.offset_bytes.saturating_sub(compiled.ro_split),
        )
    };
    Some(MetalMemRange {
        buf,
        p0: off,
        p1: off.saturating_add(binding.size_bytes.max(1)),
        is_dst,
        tensor_id,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeRangeStatus {
    Concurrent,
    Overlap { raw: bool, war: bool, alias: bool },
    MissingBind,
}

fn same_storage_family(ctx: &Context, a: TensorId, b: TensorId) -> bool {
    if a == b {
        return true;
    }
    let root = |mut id: TensorId| {
        for _ in 0..8 {
            let Some(tensor) = ctx.tensor(id) else {
                return id;
            };
            let Some(src) = tensor.view_src else {
                return id;
            };
            id = src;
        }
        id
    };
    root(a) == root(b)
}

fn node_range_status(
    compiled: &MetalCompiledGraph,
    ctx: &Context,
    tensor: &Tensor,
    node: &MetalCompiledNode,
    live: &[MetalMemRange],
) -> NodeRangeStatus {
    let mut raw = false;
    let mut war = false;
    let mut alias = false;
    let mut saw_overlap = false;
    for src_id in tensor.src.iter().flatten().chain(node.fuse_src_ids.iter()) {
        let Some(mr) = compiled_tensor_range(compiled, *src_id, false) else {
            return NodeRangeStatus::MissingBind;
        };
        for cmp in live {
            if mr.buf != cmp.buf || !cmp.is_dst {
                continue;
            }
            if !(mr.p0 < cmp.p1 && mr.p1 >= cmp.p0) {
                continue;
            }
            saw_overlap = true;
            if same_storage_family(ctx, mr.tensor_id, cmp.tensor_id) {
                raw = true;
            } else {
                alias = true;
            }
        }
    }
    let Some(mr) = compiled_tensor_range(compiled, node.output_id, true) else {
        return NodeRangeStatus::MissingBind;
    };
    for cmp in live {
        if mr.buf != cmp.buf {
            continue;
        }
        if !(mr.p0 < cmp.p1 && mr.p1 >= cmp.p0) {
            continue;
        }
        saw_overlap = true;
        if same_storage_family(ctx, mr.tensor_id, cmp.tensor_id) {
            if cmp.is_dst {
                alias = true;
            } else {
                war = true;
            }
        } else {
            alias = true;
        }
    }
    if !saw_overlap {
        NodeRangeStatus::Concurrent
    } else {
        NodeRangeStatus::Overlap { raw, war, alias }
    }
}



fn push_node_ranges(
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
    live: &mut Vec<MetalMemRange>,
) {
    for src_id in tensor.src.iter().flatten().chain(node.fuse_src_ids.iter()) {
        if let Some(mr) = compiled_tensor_range(compiled, *src_id, false) {
            live.push(mr);
        }
    }
    if let Some(mr) = compiled_tensor_range(compiled, node.output_id, true) {
        live.push(mr);
    }
}

fn prepared_node_from_plan(
    plan: &MetalGraphNodePlan,
    tail_offset_bytes: usize,
) -> MetalPreparedNode {
    MetalPreparedNode {
        node_id: plan.node_id,
        tail_offset_bytes,
        fuse_src_ids: plan.fuse_src_ids.clone(),
        output_id: plan.output_id,
        stages: plan
            .program
            .stages
            .iter()
            .map(|stage| MetalPreparedStage {
                kind: stage.kind,
                descriptor: stage.descriptor.clone(),
                c4: stage.c4,
                cnt: stage.cnt,
            })
            .collect(),
    }
}

fn collect_tensor_bindings(
    ctx: &Context,
    graph: &Graph,
    plan: &crate::metal_selector::MetalGraphPlan,
    reuse_delay: usize,
) -> Result<(BTreeMap<TensorId, MetalTensorBinding>, usize, BTreeSet<TensorId>), String> {
    let tensors = ctx.tensors();
    // Only tensors the fused execute list (plus host-read leafs) need a
    // slot. Sweeping every raw ggml node allocated fused-away NORM/MUL
    // dests and pinned them to the end — that was the 157MB→~1.7GB jump.
    let mut needed = graph.leafs.clone();
    for node in &plan.nodes {
        needed.push(node.node_id);
        needed.push(node.output_id);
        needed.extend(node.fuse_src_ids.iter().copied());
        if let Some(tensor) = tensors.get(node.node_id) {
            needed.extend(tensor.src.iter().flatten().copied());
            if let Some(view_src) = tensor.view_src {
                needed.push(view_src);
            }
        }
    }
    needed.sort_unstable();
    needed.dedup();

    // Liveness follows the *fused* execute list. Walking raw ggml nodes
    // released AdaLN sources after NORM even though the fused
    // norm+mul+add kernel runs later and still reads them — Flux then
    // ignored packed latents and decoded to gray mush.
    let last_use = tensor_last_use_plan(ctx, graph, plan);
    let mut planner = GraphBindingPlanner::new(ctx.used_mem(), reuse_delay);

    // Tensors that no node writes carry bytes that arrive BEFORE the graph
    // runs: host inputs are copied straight into the buffer at their planned
    // offset by execute(). Resolved lazily at first use, such a tensor can be
    // handed a range an earlier node already owns — Qwen3.5's
    // `hybrid_decode.inp_out_ids` was allocated at plan index 140 over a slot
    // released at index 81, so the layer-2 delta-net activation overwrote the
    // host-written row index; the final GET_ROWS then gathered out of range,
    // hidden state and logits came back all-zero, and argmax fell on the last
    // vocab id (a [PAD] token) for every generated token. Give them their
    // slots at index 0, before anything can be released into.
    let mut written: BTreeSet<TensorId> = BTreeSet::new();
    for node in &plan.nodes {
        written.insert(node.node_id);
        written.insert(node.output_id);
    }
    let storage_root = |mut id: TensorId| {
        for _ in 0..8 {
            match tensors.get(id).and_then(|tensor| tensor.view_src) {
                Some(src) => id = src,
                None => break,
            }
        }
        id
    };
    planner.set_now(0);
    for node in &plan.nodes {
        let node_srcs: Vec<TensorId> = tensors
            .get(node.node_id)
            .map(|tensor| tensor.src.iter().flatten().copied().collect())
            .unwrap_or_default();
        for src in node_srcs
            .into_iter()
            .chain(node.fuse_src_ids.iter().copied())
        {
            if !written.contains(&src) && !written.contains(&storage_root(src)) {
                planner.resolve_tensor_offset(tensors, src)?;
            }
        }
    }

    for (index, node) in plan.nodes.iter().enumerate() {
        planner.set_now(index);
        if let Some(tensor) = tensors.get(node.node_id) {
            for src in tensor.src.iter().flatten().copied() {
                planner.resolve_tensor_offset(tensors, src)?;
            }
            if let Some(view_src) = tensor.view_src {
                planner.resolve_tensor_offset(tensors, view_src)?;
            }
        }
        for &src in &node.fuse_src_ids {
            planner.resolve_tensor_offset(tensors, src)?;
        }
        planner.resolve_tensor_offset(tensors, node.node_id)?;
        planner.resolve_tensor_offset(tensors, node.output_id)?;
        planner.release_dead(tensors, &last_use, index);
    }
    planner.set_now(plan.nodes.len());
    for tensor_id in needed {
        planner.resolve_tensor_offset(tensors, tensor_id)?;
    }

    let mut bindings = BTreeMap::new();
    for (&tensor_id, &offset_bytes) in &planner.planned_offsets {
        let tensor = tensors
            .get(tensor_id)
            .ok_or_else(|| format!("graph references invalid tensor {}", tensor_id))?;
        bindings.insert(
            tensor_id,
            MetalTensorBinding {
                tensor_id,
                usage: tensor.desc.usage,
                offset_bytes,
                size_bytes: tensor.nbytes(),
                is_view: tensor.is_view(),
            },
        );
    }
    let size = planner.required_main_buffer_size();
    Ok((bindings, size, planner.released))
}

fn tensor_last_use_plan(
    ctx: &Context,
    graph: &Graph,
    plan: &crate::metal_selector::MetalGraphPlan,
) -> BTreeMap<TensorId, usize> {
    let mut last_use = BTreeMap::new();
    let end = plan.nodes.len();
    for (index, node) in plan.nodes.iter().enumerate() {
        mark_last_use(ctx, &mut last_use, node.node_id, index);
        mark_last_use(ctx, &mut last_use, node.output_id, index);
        for &src in &node.fuse_src_ids {
            mark_last_use(ctx, &mut last_use, src, index);
        }
        if let Some(tensor) = ctx.tensor(node.node_id) {
            for src in tensor.src.iter().flatten().copied() {
                mark_last_use(ctx, &mut last_use, src, index);
            }
        }
    }
    // Produced and never consumed afterwards → graph output, keep until the
    // host reads it after execute. Only the fused *output* is live; pinning
    // node_id as well kept fused-away NORM dests resident for the whole step.
    for (&id, use_i) in last_use.iter_mut() {
        if plan
            .nodes
            .get(*use_i)
            .is_some_and(|node| node.output_id == id)
        {
            *use_i = end;
        }
    }
    // Extra host-read tensors (Flux img_in probe, etc.) live in leafs even
    // when they are also consumed mid-graph. Pin them to the end so the
    // planner does not reuse the slot before readback. mark_last_use (not a
    // direct entry write) so a leaf that is a VIEW also pins its view_src
    // root — releasing the root clobbers the leaf's bytes just the same.
    for &id in &graph.leafs {
        mark_last_use(ctx, &mut last_use, id, end);
    }
    last_use
}

fn mark_last_use(
    ctx: &Context,
    last_use: &mut BTreeMap<TensorId, usize>,
    tensor_id: TensorId,
    index: usize,
) {
    last_use
        .entry(tensor_id)
        .and_modify(|current| *current = (*current).max(index))
        .or_insert(index);
    if let Some(tensor) = ctx.tensor(tensor_id) {
        if let Some(view_src) = tensor.view_src {
            mark_last_use(ctx, last_use, view_src, index);
        }
    }
}

fn reuse_cooldown() -> usize {
    std::env::var("MAKEPAD_METAL_REUSE_COOLDOWN")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(48)
}

#[derive(Debug)]
struct GraphBindingPlanner {
    next_offset: usize,
    max_end: usize,
    now: usize,
    cooldown: usize,
    planned_offsets: BTreeMap<TensorId, usize>,
    /// (offset, len, available_at plan index)
    reusable: Vec<(usize, usize, usize)>,
    owned: BTreeSet<TensorId>,
    /// Roots whose range was handed back for reuse — not readable after
    /// execute; recorded so readback can fail loudly instead of returning
    /// clobbered bytes.
    released: BTreeSet<TensorId>,
}

impl GraphBindingPlanner {
    fn new(resident_bytes: usize, cooldown: usize) -> Self {
        Self {
            next_offset: ggml_pad(resident_bytes, GGML_MEM_ALIGN),
            max_end: resident_bytes,
            now: 0,
            cooldown,
            planned_offsets: BTreeMap::new(),
            reusable: Vec::new(),
            owned: BTreeSet::new(),
            released: BTreeSet::new(),
        }
    }

    fn set_now(&mut self, now: usize) {
        self.now = now;
    }

    fn required_main_buffer_size(&self) -> usize {
        ggml_pad(self.max_end, GGML_MEM_ALIGN)
    }

    fn alloc_range(&mut self, nbytes: usize) -> Result<usize, String> {
        let size = ggml_pad(nbytes.max(1), GGML_MEM_ALIGN);
        let now = self.now;
        for index in 0..self.reusable.len() {
            let (offset, len, available_at) = self.reusable[index];
            if available_at <= now && len >= size {
                self.reusable.remove(index);
                if len > size {
                    self.reusable
                        .insert(index, (offset + size, len - size, available_at));
                }
                let end = offset
                    .checked_add(size)
                    .ok_or_else(|| "Metal binding allocation overflow".to_string())?;
                self.max_end = self.max_end.max(end);
                return Ok(offset);
            }
        }
        let offset = ggml_pad(self.next_offset, GGML_MEM_ALIGN);
        let end = offset
            .checked_add(size)
            .ok_or_else(|| "Metal binding allocation overflow".to_string())?;
        self.next_offset = end;
        self.max_end = self.max_end.max(end);
        Ok(offset)
    }

    fn release_range(&mut self, offset: usize, nbytes: usize, available_at: usize) {
        let size = ggml_pad(nbytes.max(1), GGML_MEM_ALIGN);
        self.reusable.push((offset, size, available_at));
        self.reusable.sort_unstable_by_key(|&(off, _, _)| off);
        let mut merged: Vec<(usize, usize, usize)> = Vec::new();
        for (offset, len, available_at) in self.reusable.drain(..) {
            if let Some(last) = merged.last_mut() {
                if last.0 + last.1 == offset && last.2 == available_at {
                    last.1 += len;
                    continue;
                }
            }
            merged.push((offset, len, available_at));
        }
        self.reusable = merged;
    }

    fn release_dead(
        &mut self,
        tensors: &[Tensor],
        last_use: &BTreeMap<TensorId, usize>,
        index: usize,
    ) {
        let dead: Vec<TensorId> = last_use
            .iter()
            .filter_map(|(&id, &use_i)| (use_i == index).then_some(id))
            .collect();
        let available_at = index.saturating_add(self.cooldown);
        for id in dead {
            if !self.owned.remove(&id) {
                continue;
            }
            let Some(&offset) = self.planned_offsets.get(&id) else {
                continue;
            };
            let Some(tensor) = tensors.get(id) else {
                continue;
            };
            self.release_range(offset, tensor.nbytes(), available_at);
            self.released.insert(id);
        }
    }

    fn resolve_tensor_offset(
        &mut self,
        tensors: &[Tensor],
        tensor_id: TensorId,
    ) -> Result<usize, String> {
        if let Some(&offset) = self.planned_offsets.get(&tensor_id) {
            return Ok(offset);
        }

        let tensor = tensors
            .get(tensor_id)
            .ok_or_else(|| format!("graph references invalid tensor {}", tensor_id))?;

        let offset = if tensor.is_view() {
            let src_id = tensor
                .view_src
                .ok_or_else(|| format!("view tensor {} is missing view source", tensor.id))?;
            let src = tensors.get(src_id).ok_or_else(|| {
                format!(
                    "tensor {} references invalid view source {}",
                    tensor.id, src_id
                )
            })?;
            let src_offset = self.resolve_tensor_offset(tensors, src_id)?;
            let offset = src_offset
                .checked_add(tensor.view_offs)
                .ok_or_else(|| format!("tensor {} view offset overflow", tensor.id))?;
            let src_end = src_offset
                .checked_add(src.nbytes())
                .ok_or_else(|| format!("tensor {} source byte range overflow", src.id))?;
            let view_end = offset
                .checked_add(tensor.nbytes())
                .ok_or_else(|| format!("tensor {} view byte range overflow", tensor.id))?;
            if view_end > src_end {
                return Err(format!(
                    "tensor {} view exceeds source {} byte range",
                    tensor.id, src.id
                ));
            }
            offset
        } else if let Some(offset) = tensor.data_offset {
            offset
        } else {
            let offset = self.alloc_range(tensor.nbytes())?;
            self.owned.insert(tensor_id);
            offset
        };

        let end = offset
            .checked_add(tensor.nbytes())
            .ok_or_else(|| format!("tensor {} byte range overflow", tensor.id))?;
        self.max_end = self.max_end.max(end);
        self.planned_offsets.insert(tensor_id, offset);
        Ok(offset)
    }
}

/// Host bytes written per `write_buffer` call when seeding a main buffer.
const MAIN_BUFFER_WRITE_CHUNK: usize = 32 << 20;

/// The main buffer with exactly the contents `collect_main_buffer_bytes`
/// would produce (the used arena prefix, zeros after it, `len.max(1)`
/// bytes), built on the device from bounded host chunks, so no host
/// allocation the size of the whole planned buffer (multi-GiB for large
/// graphs) is needed; such a request can fail under an embedding host's
/// capped allocator. The tail is zeroed explicitly rather than relying on
/// new Metal buffers being zero-filled.
fn create_main_buffer(
    runtime: &MetalRuntime,
    ctx: &Context,
    len: usize,
    storage: BufferStorageMode,
) -> Result<makepad_ai_metal::MetalBuffer, String> {
    let used = main_buffer_used_bytes(ctx, len)?;
    let total = len.max(1);
    let buffer = runtime.create_buffer(total, storage)?;
    for (index, chunk) in ctx.mem_buffer()[..used].chunks(MAIN_BUFFER_WRITE_CHUNK).enumerate() {
        runtime.write_buffer(&buffer, index * MAIN_BUFFER_WRITE_CHUNK, chunk)?;
    }
    if used < total {
        let zeros = vec![0u8; MAIN_BUFFER_WRITE_CHUNK.min(total - used)];
        let mut offset = used;
        while offset < total {
            let count = (total - offset).min(zeros.len());
            runtime.write_buffer(&buffer, offset, &zeros[..count])?;
            offset += count;
        }
    }
    Ok(buffer)
}

fn collect_main_buffer_bytes(ctx: &Context, len: usize) -> Result<Vec<u8>, String> {
    let used = main_buffer_used_bytes(ctx, len)?;
    let mut bytes = vec![0u8; len.max(1)];
    bytes[..used].copy_from_slice(&ctx.mem_buffer()[..used]);
    Ok(bytes)
}

/// The arena prefix a main buffer of `len` bytes starts with, validated.
fn main_buffer_used_bytes(ctx: &Context, len: usize) -> Result<usize, String> {
    let src = ctx.mem_buffer();
    // Two-region: mem_buffer is only the dirty prefix. used_mem is a
    // logical offset (ro_split + dirty_used).
    let used = if ctx.ro_split() != 0 {
        ctx.used_mem().saturating_sub(ctx.ro_split()).min(src.len())
    } else {
        ctx.used_mem()
    };
    if used > len {
        return Err(format!(
            "context memory image ({}) exceeds prepared main buffer size ({})",
            used, len
        ));
    }
    if used > src.len() {
        return Err(format!(
            "context memory image ({}) exceeds arena length ({})",
            used,
            src.len()
        ));
    }
    Ok(used)
}

thread_local! {
    static SPLASH_LIBRARY: RefCell<Option<SplashMetalLibrary>> = const { RefCell::new(None) };
}

fn dispatch_splash_node(
    runtime: &MetalRuntime,
    compiled: &MetalCompiledGraph,
    name: &str,
    grid: [u32; 3],
    buffers: &[(&str, TensorId)],
    integers: &[(&str, u32)],
    floats: &[(&str, f32)],
) -> Result<(), String> {
    dispatch_splash_node_constants(runtime, compiled, name, &[], grid, buffers, integers, floats)
}

/// [`dispatch_splash_node`] for a specialization of the kernel by its pipeline constants. A
/// `workgroup_size` of 1024 the pipeline cannot run (registers) drops to 256; the kernels
/// that take 1024 loop over their row at any size.
#[allow(clippy::too_many_arguments)]
fn dispatch_splash_node_constants(
    runtime: &MetalRuntime,
    compiled: &MetalCompiledGraph,
    name: &str,
    constants: &[(&str, u32)],
    grid: [u32; 3],
    buffers: &[(&str, TensorId)],
    integers: &[(&str, u32)],
    floats: &[(&str, f32)],
) -> Result<(), String> {
    if grid.contains(&0) {
        return Ok(());
    }
    SPLASH_LIBRARY.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(SplashMetalLibrary::new_llm()?);
        }
        let library = slot.as_mut().unwrap();
        let mut kernel = library.get_constants(runtime, name, constants)?;
        let threads: u64 = kernel.layout.workgroup.iter().map(|&n| u64::from(n)).product();
        if kernel.pipeline.max_threads_per_threadgroup < threads {
            let mut smaller = [("", 0); makepad_ai_metal::splash_library::MAX_SPLASH_CONSTANTS];
            let mut changed = false;
            for (slot, &(field, value)) in smaller.iter_mut().zip(constants) {
                *slot = (field, value);
                if field == "workgroup_size" && value > 256 {
                    slot.1 = 256;
                    changed = true;
                }
            }
            if !changed {
                return Err(format!(
                    "{name}: {threads} threads exceed the pipeline's {}",
                    kernel.pipeline.max_threads_per_threadgroup
                ));
            }
            kernel = library.get_constants(runtime, name, &smaller[..constants.len()])?;
        }
        let mut args = SplashMetalArgs::new(&kernel);
        for &(name, value) in integers {
            args = args.u32(name, value);
        }
        for &(name, value) in floats {
            args = args.f32(name, value);
        }
        let buffers: Vec<_> = buffers
            .iter()
            .map(|&(name, id)| {
                let buffer = buffer_ref(compiled, 0, id);
                (name, buffer.buffer, buffer.offset_bytes)
            })
            .collect();
        let [width, height, depth] = grid.map(u64::from);
        dispatch_splash_metal(runtime, &kernel, &args, &buffers, MetalSize { width, height, depth }, false)
    })
}

/// Workgroup size of a vec4 row kernel (norms): one vec4 per invocation up to 1024.
fn splash_row_wg(n4: u32) -> u32 {
    if n4 <= 32 {
        32
    } else if n4 <= 256 {
        256
    } else {
        1024
    }
}

/// A tensor's strides in vec4 units when the vec4 kernels can read it: f32 elements,
/// unit inner stride, a row of whole vec4s, 16-byte aligned base and higher strides (a
/// dimension of 1 never steps, so its stride is 0).
fn splash_v4_strides(compiled: &MetalCompiledGraph, id: TensorId, ne: [u32; 4], s: [u32; 4]) -> Option<[u32; 4]> {
    let binding = compiled.bindings.get(&id)?;
    if s[0] != 1 || ne[0] % 4 != 0 || resolve_buffer_offset(compiled, binding.offset_bytes).1 % 16 != 0 {
        return None;
    }
    let mut out = [1, 0, 0, 0];
    for axis in 1..4 {
        if ne[axis] > 1 {
            if s[axis] % 4 != 0 {
                return None;
            }
            out[axis] = s[axis] / 4;
        }
    }
    Some(out)
}

/// The kernels address tensors in 32-bit element units.
fn splash_f32_layout(t: &Tensor) -> Option<([u32; 4], [u32; 4])> {
    if t.desc.ty != TensorType::F32 {
        return None;
    }
    let mut dims = [0; 4];
    let mut strides = [0; 4];
    for axis in 0..4 {
        if t.nb[axis] % 4 != 0 {
            return None;
        }
        dims[axis] = u32::try_from(t.ne[axis]).ok()?;
        strides[axis] = u32::try_from(t.nb[axis] / 4).ok()?;
    }
    let elements = dims.iter().try_fold(1u32, |count, &dim| count.checked_mul(dim))?;
    if elements > 0 {
        dims.iter()
            .zip(strides)
            .try_fold(0u32, |max, (&dim, stride)| max.checked_add((dim - 1).checked_mul(stride)?))?;
    }
    Some((dims, strides))
}

fn try_splash_node(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<bool, String> {
    let mode = splash_mode();
    if mode == SplashOpMode::Legacy || (!node.fuse_src_ids.is_empty() && tensor.op != Op::RmsNorm) {
        return Ok(false);
    }
    if !matches!(
        tensor.op,
        Op::Norm
            | Op::RmsNorm
            | Op::L2Norm
            | Op::SoftMax
            | Op::Rope
            | Op::Unary
            | Op::Sqr
            | Op::Sqrt
            | Op::Sin
            | Op::Cos
            | Op::Log
            | Op::Glu
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Div
            | Op::SsmConv
            | Op::GatedDeltaNet
    ) {
        return Ok(false);
    }
    let Some(x_id) = tensor_src_opt(tensor, 0) else { return Ok(false) };
    let Some(x) = ctx.tensor(x_id) else { return Ok(false) };
    let Some(dst) = ctx.tensor(node.output_id) else { return Ok(false) };
    let Some((ne, xs)) = splash_f32_layout(x) else { return Ok(false) };
    let Some((_, ds)) = splash_f32_layout(dst) else { return Ok(false) };
    let out = node.output_id;
    let input = |slot| {
        let id = tensor_src_opt(tensor, slot)?;
        Some((id, ctx.tensor(id)?))
    };
    let flat_grid = |n: u32| {
        let count = n.div_ceil(256);
        let x = count.min(65535);
        [x, count.div_ceil(x.max(1)), 1]
    };
    // vec4 grid-stride kernels: about four vec4 per invocation.
    let stride_grid = |n4: u32| [n4.div_ceil(256 * 4).clamp(1, 4096), 1, 1];
    let x4 = splash_v4_strides(compiled, x_id, ne, xs);
    let d4 = splash_f32_layout(dst).and_then(|(dn, _)| splash_v4_strides(compiled, out, dn, ds));
    let flat4 = |ids: &[TensorId], n: u32| {
        n % 4 == 0
            && ids.iter().all(|id| {
                compiled
                    .bindings
                    .get(id)
                    .is_some_and(|b| resolve_buffer_offset(compiled, b.offset_bytes).1 % 16 == 0)
            })
    };
    match tensor.op {
        Op::Norm if ne[0] > 0 && x4.is_some() && d4.is_some() => {
            let (x4, d4) = (x4.unwrap(), d4.unwrap());
            let wg = splash_row_wg(ne[0] / 4);
            dispatch_splash_node_constants(
                runtime,
                compiled,
                "layer_norm_v4",
                &[("workgroup_size", wg), ("simd32", 1)],
                [ne[1], ne[2], ne[3]],
                &[("x", x_id), ("dst", out)],
                &[
                    ("ne0", ne[0]),
                    ("x_s1", x4[1]),
                    ("x_s2", x4[2]),
                    ("x_s3", x4[3]),
                    ("d_s1", d4[1]),
                    ("d_s2", d4[2]),
                    ("d_s3", d4[3]),
                ],
                &[("eps", tensor.op_param_f32(0))],
            )?;
        }
        Op::Norm if xs[0] == 1 && ds[0] == 1 => {
            dispatch_splash_node(
                runtime,
                compiled,
                "layer_norm",
                [ne[1], ne[2], ne[3]],
                &[("x", x_id), ("dst", out)],
                &[
                    ("ne0", ne[0]),
                    ("x_s1", xs[1]),
                    ("x_s2", xs[2]),
                    ("x_s3", xs[3]),
                    ("d_s1", ds[1]),
                    ("d_s2", ds[2]),
                    ("d_s3", ds[3]),
                ],
                &[("eps", tensor.op_param_f32(0))],
            )?;
        }
        Op::RmsNorm if !node.fuse_src_ids.is_empty() => {
            if xs[0] != 1 || ds[0] != 1 || node.fuse_src_ids.len() > 2 {
                return Ok(false);
            }
            let mul_id = node.fuse_src_ids[0];
            let add_id = node.fuse_src_ids.get(1).copied();
            let Some((mn, ms)) = ctx.tensor(mul_id).and_then(splash_f32_layout) else { return Ok(false) };
            let Some((an, as_elt)) = ctx.tensor(add_id.unwrap_or(x_id)).and_then(splash_f32_layout) else {
                return Ok(false);
            };
            if ms[0] != 1 || as_elt[0] != 1 || mn.contains(&0) || (add_id.is_some() && an.contains(&0)) {
                return Ok(false);
            }
            let m4 = splash_v4_strides(compiled, mul_id, mn, ms).filter(|_| mn[0] <= ne[0]);
            let a4 = match add_id {
                Some(id) => splash_v4_strides(compiled, id, an, as_elt).filter(|_| an[0] <= ne[0]),
                None => Some([1, 0, 0, 0]),
            };
            if let (Some(x4), Some(d4), Some(m4), Some(a4)) = (x4, d4, m4, a4) {
                let has_add = add_id.is_some();
                let (an, a4) = if has_add { (an, a4) } else { (mn, m4) };
                dispatch_splash_node_constants(
                    runtime,
                    compiled,
                    "rms_norm_mul_4d_v4",
                    &[
                        ("workgroup_size", splash_row_wg(ne[0] / 4)),
                        ("simd32", 1),
                        ("has_add_const", u32::from(has_add)),
                        ("mul_row_bc", u32::from(mn[0] != ne[0])),
                        ("add_row_bc", u32::from(has_add && an[0] != ne[0])),
                    ],
                    [ne[1], ne[2], ne[3]],
                    &[("x", x_id), ("dst", out), ("mul", mul_id), ("add", add_id.unwrap_or(mul_id))],
                    &[
                        ("ncols", ne[0]),
                        ("x_s1", x4[1]),
                        ("x_s2", x4[2]),
                        ("x_s3", x4[3]),
                        ("d_s1", d4[1]),
                        ("d_s2", d4[2]),
                        ("d_s3", d4[3]),
                        ("mul_s1", m4[1]),
                        ("mul_s2", m4[2]),
                        ("mul_s3", m4[3]),
                        ("mul_ne0_4", mn[0] / 4),
                        ("mul_ne1", mn[1]),
                        ("mul_ne2", mn[2]),
                        ("mul_ne3", mn[3]),
                        ("add_s1", a4[1]),
                        ("add_s2", a4[2]),
                        ("add_s3", a4[3]),
                        ("add_ne0_4", an[0] / 4),
                        ("add_ne1", an[1]),
                        ("add_ne2", an[2]),
                        ("add_ne3", an[3]),
                    ],
                    &[("eps", tensor.op_param_f32(0))],
                )?;
                return Ok(true);
            }
            dispatch_splash_node(
                runtime,
                compiled,
                "rms_norm_mul_4d",
                [ne[1], ne[2], ne[3]],
                &[("x", x_id), ("dst", out), ("mul", mul_id), ("add", add_id.unwrap_or(x_id))],
                &[
                    ("ncols", ne[0]),
                    ("x_s1", xs[1]),
                    ("x_s2", xs[2]),
                    ("x_s3", xs[3]),
                    ("d_s1", ds[1]),
                    ("d_s2", ds[2]),
                    ("d_s3", ds[3]),
                    ("has_add", u32::from(add_id.is_some())),
                    ("mul_s1", ms[1]),
                    ("mul_s2", ms[2]),
                    ("mul_s3", ms[3]),
                    ("mul_ne0", mn[0]),
                    ("mul_ne1", mn[1]),
                    ("mul_ne2", mn[2]),
                    ("mul_ne3", mn[3]),
                    ("add_s1", as_elt[1]),
                    ("add_s2", as_elt[2]),
                    ("add_s3", as_elt[3]),
                    ("add_ne0", an[0]),
                    ("add_ne1", an[1]),
                    ("add_ne2", an[2]),
                    ("add_ne3", an[3]),
                ],
                &[("eps", tensor.op_param_f32(0))],
            )?;
        }
        Op::RmsNorm | Op::L2Norm if xs[0] == 1 && ds[0] == 1 => {
            let Some(rows) = ne[1].checked_mul(ne[2]).and_then(|n| n.checked_mul(ne[3])) else {
                return Ok(false);
            };
            // Metal clamps the length. The shared kernel clamps its square.
            let mut eps = tensor.op_param_f32(0);
            if tensor.op == Op::L2Norm {
                let squared = eps.max(0.0).powi(2);
                if (eps > 0.0 && !squared.is_normal()) || !eps.is_finite() {
                    return Ok(false);
                }
                eps = squared;
            }
            if let (Some(x4), Some(d4)) = (x4, d4) {
                dispatch_splash_node_constants(
                    runtime,
                    compiled,
                    "norm_v4",
                    &[
                        ("workgroup_size", splash_row_wg(ne[0] / 4)),
                        ("simd32", 1),
                        ("l2_const", u32::from(tensor.op == Op::L2Norm)),
                    ],
                    [ne[1], ne[2], ne[3]],
                    &[("x", x_id), ("dst", out)],
                    &[
                        ("ne0", ne[0]),
                        ("x_s1", x4[1]),
                        ("x_s2", x4[2]),
                        ("x_s3", x4[3]),
                        ("d_s1", d4[1]),
                        ("d_s2", d4[2]),
                        ("d_s3", d4[3]),
                    ],
                    &[("eps", eps)],
                )?;
                return Ok(true);
            }
            dispatch_splash_node(
                runtime,
                compiled,
                "norm",
                [rows, 1, 1],
                &[("x", x_id), ("dst", out), ("w", x_id)],
                &[
                    ("ne0", ne[0]),
                    ("ne1", ne[1]),
                    ("ne2", ne[2]),
                    ("w_mode", 0),
                    ("l2", u32::from(tensor.op == Op::L2Norm)),
                    ("x_nb1", xs[1]),
                    ("x_nb2", xs[2]),
                    ("x_nb3", xs[3]),
                    ("d_nb1", ds[1]),
                    ("d_nb2", ds[2]),
                    ("d_nb3", ds[3]),
                ],
                &[("eps", eps)],
            )?;
        }
        Op::SoftMax
            if xs[0] == 1
                && ds[0] == 1
                && ne[3] == 1
                && tensor.op_param_f32(1) == 0.0
                && tensor_src_opt(tensor, 2).is_none() =>
        {
            let (mask_id, mask) = input(1).unwrap_or((x_id, x));
            let Some((mn, ms)) = splash_f32_layout(mask) else { return Ok(false) };
            if ms[0] != 1 || mn[0] < ne[0] || mn[1] == 0 || mn[2] == 0 {
                return Ok(false);
            }
            let has_mask = input(1).is_some();
            let m4 = if has_mask { splash_v4_strides(compiled, mask_id, mn, ms) } else { Some([1, 0, 0, 0]) };
            if let (Some(x4), Some(d4), Some(m4)) = (x4, d4, m4) {
                let n4 = ne[0] / 4;
                let wg = if ne[1].saturating_mul(ne[2]) >= 256 || n4 <= 32 { 32 } else { 256 };
                dispatch_splash_node_constants(
                    runtime,
                    compiled,
                    "softmax_mask_v4",
                    &[("workgroup_size", wg), ("simd32", 1), ("has_mask_const", u32::from(has_mask))],
                    [ne[1], ne[2], 1],
                    &[("x", x_id), ("mask", mask_id), ("dst", out)],
                    &[
                        ("ncols", ne[0]),
                        ("x_s1", x4[1]),
                        ("x_s2", x4[2]),
                        ("mask_s1", m4[1]),
                        ("mask_s2", m4[2]),
                        ("mask_ne1", mn[1]),
                        ("mask_ne2", mn[2]),
                        ("d_s1", d4[1]),
                        ("d_s2", d4[2]),
                    ],
                    &[("scale", tensor.op_param_f32(0))],
                )?;
                return Ok(true);
            }
            dispatch_splash_node(
                runtime,
                compiled,
                "softmax_mask",
                [ne[1], ne[2], 1],
                &[("x", x_id), ("mask", mask_id), ("dst", out)],
                &[
                    ("ncols", ne[0]),
                    ("has_mask", u32::from(input(1).is_some())),
                    ("x_s1", xs[1]),
                    ("x_s2", xs[2]),
                    ("mask_s1", ms[1]),
                    ("mask_s2", ms[2]),
                    ("mask_ne1", mn[1]),
                    ("mask_ne2", mn[2]),
                    ("d_s1", ds[1]),
                    ("d_s2", ds[2]),
                ],
                &[("scale", tensor.op_param_f32(0))],
            )?;
        }
        Op::Unary | Op::Sqr | Op::Sqrt | Op::Sin | Op::Cos | Op::Log
            if x.is_contiguous() && dst.is_contiguous() =>
        {
            let op = match tensor.op {
                Op::Unary => match tensor.op_param_i32(0) {
                    n @ 0..=16 => n as u32,
                    _ => return Ok(false),
                },
                Op::Sqr => 66,
                Op::Sqrt => 67,
                Op::Sin => 64,
                Op::Cos => 65,
                Op::Log => 68,
                _ => unreachable!(),
            };
            let n: u32 = ne.into_iter().product();
            if flat4(&[x_id, out], n) {
                let n4 = n / 4;
                dispatch_splash_node_constants(
                    runtime,
                    compiled,
                    "unary_v4",
                    &[("op", op)],
                    stride_grid(n4),
                    &[("x", x_id), ("dst", out)],
                    &[("n4", n4)],
                    &[],
                )?;
                return Ok(true);
            }
            let grid = flat_grid(n);
            dispatch_splash_node(
                runtime,
                compiled,
                "unary",
                grid,
                &[("x", x_id), ("dst", out), ("g", x_id), ("bias", x_id)],
                &[
                    ("n", n),
                    ("groups_x", grid[0]),
                    ("op", op),
                    ("gated", 0),
                    ("g_width", 0),
                    ("add_width", 0),
                ],
                &[],
            )?;
        }
        Op::Glu
            if x.is_contiguous()
                && dst.is_contiguous()
                && tensor.op_param_f32(2) == 0.0
                && tensor.op_param_f32(3) == 0.0 =>
        {
            let Some((b_id, b)) = input(1) else { return Ok(false) };
            let op = tensor.op_param_i32(0);
            if !matches!(op, 0..=2 | 4..=5)
                || tensor.op_param_i32(1) != 0
                || b.desc.ty != TensorType::F32
                || !b.is_contiguous()
                || b.ne != x.ne
                || dst.ne != x.ne
            {
                return Ok(false);
            }
            let n: u32 = ne.into_iter().product();
            if flat4(&[x_id, b_id, out], n) {
                let n4 = n / 4;
                dispatch_splash_node_constants(
                    runtime,
                    compiled,
                    "glu_v4",
                    &[("op", op as u32)],
                    stride_grid(n4),
                    &[("a", x_id), ("b", b_id), ("dst", out)],
                    &[("n4", n4)],
                    &[],
                )?;
                return Ok(true);
            }
            let grid = flat_grid(n);
            dispatch_splash_node(
                runtime,
                compiled,
                "glu",
                grid,
                &[("a", x_id), ("b", b_id), ("dst", out)],
                &[("n", n), ("groups_x", grid[0]), ("op", op as u32)],
                &[],
            )?;
        }
        Op::Add | Op::Sub | Op::Mul | Op::Div => {
            let Some((b_id, b)) = input(1) else { return Ok(false) };
            let Some((bn, bs)) = splash_f32_layout(b) else { return Ok(false) };
            if bn.contains(&0) || dst.ne != x.ne {
                return Ok(false);
            }
            let op = match tensor.op {
                Op::Add => 0,
                Op::Sub => 1,
                Op::Mul => 2,
                Op::Div => 3,
                _ => unreachable!(),
            };
            let total: u32 = ne.into_iter().product();
            let b4 = splash_v4_strides(compiled, b_id, bn, bs).filter(|_| bn[0] <= ne[0]);
            let ne0_4 = ne[0] / 4;
            let rows = ne[1].saturating_mul(ne[2]).saturating_mul(ne[3]);
            if let (Some(x4), Some(d4), Some(b4)) = (x4, d4, b4) {
                if ne[2] <= 65535 && ne[3] <= 65535 && (rows >= 16 || ne0_4 <= 4096) {
                    dispatch_splash_node_constants(
                        runtime,
                        compiled,
                        "binary_v4",
                        &[
                            ("op", op),
                            ("workgroup_size", if ne0_4 <= 32 { 32 } else { 256 }),
                            ("b_col_bc", u32::from(bn[0] != ne[0])),
                        ],
                        [ne[1], ne[2], ne[3]],
                        &[("a", x_id), ("b", b_id), ("dst", out)],
                        &[
                            ("ne0_4", ne0_4),
                            ("b_ne0_4", bn[0] / 4),
                            ("b_ne1", bn[1]),
                            ("b_ne2", bn[2]),
                            ("b_ne3", bn[3]),
                            ("a_s1", x4[1]),
                            ("a_s2", x4[2]),
                            ("a_s3", x4[3]),
                            ("b_s1", b4[1]),
                            ("b_s2", b4[2]),
                            ("b_s3", b4[3]),
                            ("d_s1", d4[1]),
                            ("d_s2", d4[2]),
                            ("d_s3", d4[3]),
                        ],
                        &[],
                    )?;
                    return Ok(true);
                }
            }
            dispatch_splash_node(
                runtime,
                compiled,
                "binary_4d",
                [total.div_ceil(256).min(65535), 1, 1],
                &[("a", x_id), ("b", b_id), ("dst", out)],
                &[
                    ("op", op),
                    ("total", total),
                    ("ne0", ne[0]),
                    ("ne1", ne[1]),
                    ("ne2", ne[2]),
                    ("b_ne0", bn[0]),
                    ("b_ne1", bn[1]),
                    ("b_ne2", bn[2]),
                    ("b_ne3", bn[3]),
                    ("a_s0", xs[0]),
                    ("a_s1", xs[1]),
                    ("a_s2", xs[2]),
                    ("a_s3", xs[3]),
                    ("b_s0", bs[0]),
                    ("b_s1", bs[1]),
                    ("b_s2", bs[2]),
                    ("b_s3", bs[3]),
                    ("d_s0", ds[0]),
                    ("d_s1", ds[1]),
                    ("d_s2", ds[2]),
                    ("d_s3", ds[3]),
                ],
                &[],
            )?;
        }
        Op::Rope if tensor_src_opt(tensor, 2).is_none() => {
            use crate::{GGML_ROPE_TYPE_IMROPE, GGML_ROPE_TYPE_MROPE, GGML_ROPE_TYPE_NEOX};
            let mode = tensor.op_param_i32(2);
            let Some((pos_id, pos)) = input(1) else { return Ok(false) };
            let Ok(d) = u32::try_from(tensor.op_param_i32(1)) else { return Ok(false) };
            if !matches!(mode, GGML_ROPE_TYPE_NEOX | GGML_ROPE_TYPE_MROPE | GGML_ROPE_TYPE_IMROPE)
                || pos.desc.ty != TensorType::I32
                || !pos.is_contiguous()
                || d == 0
                || d > ne[0]
                || (d | ne[0]) % 2 != 0
                || pos.ne[0] < i64::from(ne[2]) * if mode == GGML_ROPE_TYPE_NEOX { 1 } else { 4 }
            {
                return Ok(false);
            }
            let sections = if mode == GGML_ROPE_TYPE_NEOX {
                [d / 2, 0, 0, 0]
            } else {
                let mut sections = [0; 4];
                for (i, section) in sections.iter_mut().enumerate() {
                    let Ok(n) = u32::try_from(tensor.op_param_i32(11 + i)) else { return Ok(false) };
                    *section = n;
                }
                if sections.iter().try_fold(0u32, |s, n| s.checked_add(*n)).unwrap_or(0) == 0 {
                    return Ok(false);
                }
                sections
            };
            let freq = tensor.op_param_f32(5);
            let corr = |beta: f32| {
                d as f32 * ((tensor.op_param_i32(4) as f32 / (beta * 2.0 * std::f32::consts::PI)).ln())
                    / (2.0 * freq.ln())
            };
            dispatch_splash_node(
                runtime,
                compiled,
                "rope_multi",
                [ne[1], ne[2], ne[3]],
                &[("src", x_id), ("pos", pos_id), ("dst", out)],
                &[
                    ("ne0", ne[0]),
                    ("ne2", ne[2]),
                    ("n_dims", d),
                    ("imrope", u32::from(mode == GGML_ROPE_TYPE_IMROPE)),
                    ("sect_0", sections[0]),
                    ("sect_1", sections[1]),
                    ("sect_2", sections[2]),
                    ("sect_3", sections[3]),
                    ("s_nb0", xs[0]),
                    ("s_nb1", xs[1]),
                    ("s_nb2", xs[2]),
                    ("s_nb3", xs[3]),
                    ("d_nb0", ds[0]),
                    ("d_nb1", ds[1]),
                    ("d_nb2", ds[2]),
                    ("d_nb3", ds[3]),
                ],
                &[
                    ("freq_base", freq),
                    ("freq_scale", tensor.op_param_f32(6)),
                    ("ext_factor", tensor.op_param_f32(7)),
                    ("attn_factor", tensor.op_param_f32(8)),
                    ("corr0", corr(tensor.op_param_f32(9)).floor().max(0.0)),
                    ("corr1", corr(tensor.op_param_f32(10)).ceil().min(d as f32 - 1.0)),
                ],
            )?;
        }
        Op::SsmConv => {
            let Some((w_id, w)) = input(1) else { return Ok(false) };
            let Some((wn, ws)) = splash_f32_layout(w) else { return Ok(false) };
            let Some((dn, _)) = splash_f32_layout(dst) else { return Ok(false) };
            if ws[0] != 1 {
                return Ok(false);
            }
            if dn[1] >= 4 && xs[0] == 1 && ds[0] == 1 {
                dispatch_splash_node_constants(
                    runtime,
                    compiled,
                    "ssm_conv_batched",
                    &[("conv4", u32::from(wn[0] == 4)), ("silu", 0)],
                    [dn[0].div_ceil(32), dn[1].div_ceil(32), dn[2]],
                    &[("src", x_id), ("w", w_id), ("dst", out)],
                    &[
                        ("d_conv", wn[0]),
                        ("d_inner", dn[0]),
                        ("n_tokens", dn[1]),
                        ("s_nb0", xs[0]),
                        ("s_nb1", xs[1]),
                        ("s_nb2", xs[2]),
                        ("w_nb1", ws[1]),
                        ("d_nb0", ds[0]),
                        ("d_nb1", ds[1]),
                        ("d_nb2", ds[2]),
                    ],
                    &[],
                )?;
                return Ok(true);
            }
            dispatch_splash_node(
                runtime,
                compiled,
                "ssm_conv",
                [dn[0].div_ceil(128), dn[1], dn[2]],
                &[("src", x_id), ("w", w_id), ("dst", out)],
                &[
                    ("d_conv", wn[0]),
                    ("d_inner", dn[0]),
                    ("silu", 0),
                    ("s_nb0", xs[0]),
                    ("s_nb1", xs[1]),
                    ("s_nb2", xs[2]),
                    ("w_nb1", ws[1]),
                    ("d_nb0", ds[0]),
                    ("d_nb1", ds[1]),
                    ("d_nb2", ds[2]),
                ],
                &[],
            )?;
        }
        Op::GatedDeltaNet => {
            let (Some((k_id, k)), Some((v_id, v)), Some((g_id, g)), Some((b_id, b)), Some((s_id, state))) =
                (input(1), input(2), input(3), input(4), input(5))
            else {
                return Ok(false);
            };
            let Some((kn, ks)) = splash_f32_layout(k) else { return Ok(false) };
            let Some(([sv, heads, tokens, seqs], vs)) = splash_f32_layout(v) else { return Ok(false) };
            if ![g, b, state, dst].iter().all(|t| t.desc.ty == TensorType::F32 && t.is_contiguous())
                || !matches!(sv, 32 | 64 | 96 | 128 | 160 | 192 | 224 | 256)
                || ne[0] != sv
                || kn[0] != sv
                || ne[1] == 0
                || kn[1] == 0
                || xs[0] != 1
                || ks[0] != 1
                || vs[0] != 1
                || ne[3] != seqs
                || kn[3] != seqs
                || !(g.ne[0] == 1 || g.ne[0] == i64::from(sv))
            {
                return Ok(false);
            }
            let vector = sv == 128
                && xs[1..].iter().chain(&ks[1..]).all(|s| s % 4 == 0)
                && [x_id, k_id, s_id, out]
                    .iter()
                    .all(|&id| buffer_ref(compiled, 0, id).offset_bytes % 16 == 0);
            let checkpoints = tensor.op_param_i32(0) != 0;
            let scalar_gate = g.ne[0] == 1;
            let g_aligned = buffer_ref(compiled, 0, g_id).offset_bytes % 16 == 0;
            let (name, constants): (&str, &[(&str, u32)]) = match (vector, scalar_gate, g_aligned) {
                (true, true, _) => (
                    if checkpoints { "gated_delta_net_v4_checkpoints" } else { "gated_delta_net_v4" },
                    &[("simd32", 1), ("gate_mode", 1)],
                ),
                (true, false, true) => (
                    if checkpoints { "gated_delta_net_v4_vecg_checkpoints" } else { "gated_delta_net_v4_vecg" },
                    &[("simd32", 1)],
                ),
                (true, false, false) => (
                    if checkpoints { "gated_delta_net_v4_checkpoints" } else { "gated_delta_net_v4" },
                    &[("simd32", 1), ("gate_mode", 2)],
                ),
                (false, _, _) => (
                    if checkpoints { "gated_delta_net_checkpoints" } else { "gated_delta_net" },
                    &[("simd32", 1)],
                ),
            };
            dispatch_splash_node_constants(
                runtime,
                compiled,
                name,
                constants,
                [sv / 4, heads, seqs],
                &[
                    ("q", x_id),
                    ("k", k_id),
                    ("v", v_id),
                    ("g", g_id),
                    ("g4", g_id),
                    ("beta", b_id),
                    ("state", s_id),
                    ("dst", out),
                    ("q4", x_id),
                    ("k4", k_id),
                    ("state4", s_id),
                    ("dst4", out),
                ],
                &[
                    ("sv", sv),
                    ("h", heads),
                    ("n_tokens", tokens),
                    ("n_seqs", seqs),
                    ("gate_g", g.ne[0] as u32),
                    ("q_heads", ne[1]),
                    ("k_heads", kn[1]),
                    ("q_h", xs[1]),
                    ("q_t", xs[2]),
                    ("q_s", xs[3]),
                    ("k_h", ks[1]),
                    ("k_t", ks[2]),
                    ("k_s", ks[3]),
                    ("v_h", vs[1]),
                    ("v_t", vs[2]),
                    ("v_s", vs[3]),
                ],
                &[],
            )?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn execute_node(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    if try_splash_node(runtime, ctx, compiled, tensor, node)? { return Ok(()) }
    match tensor.op {
        Op::Concat => dispatch_concat(runtime, ctx, compiled, tensor, node),
        Op::AddId => dispatch_add_id(runtime, ctx, compiled, tensor, node),
        Op::GetRows => dispatch_get_rows(runtime, ctx, compiled, tensor, node),
        Op::SetRows => dispatch_set_rows(runtime, ctx, compiled, tensor, node),
        Op::Repeat => dispatch_repeat(runtime, ctx, compiled, tensor, node),
        Op::Add | Op::Sub | Op::Mul | Op::Div => dispatch_bin(runtime, ctx, compiled, tensor, node),
        Op::Scale
        | Op::Fill
        | Op::Clamp
        | Op::LeakyRelu
        | Op::Sqr
        | Op::Sqrt
        | Op::Sin
        | Op::Cos
        | Op::Log
        | Op::Unary => dispatch_unary(runtime, ctx, compiled, tensor, node),
        Op::Glu => dispatch_glu(runtime, ctx, compiled, tensor, node),
        Op::CumSum => dispatch_cumsum(runtime, ctx, compiled, tensor, node),
        Op::Diag => dispatch_diag(runtime, ctx, compiled, tensor, node),
        Op::Pad => dispatch_pad(runtime, ctx, compiled, tensor, node),
        Op::Tri => dispatch_tri(runtime, ctx, compiled, tensor, node),
        Op::SolveTri => dispatch_solve_tri(runtime, ctx, compiled, tensor, node),
        Op::SumRows | Op::Mean => dispatch_sum_rows(runtime, ctx, compiled, tensor, node),
        Op::SoftMax => dispatch_soft_max(runtime, ctx, compiled, tensor, node),
        Op::Norm => dispatch_norm(runtime, ctx, compiled, tensor, node, false),
        Op::RmsNorm => dispatch_norm(runtime, ctx, compiled, tensor, node, true),
        Op::L2Norm => dispatch_l2_norm(runtime, ctx, compiled, tensor, node),
        Op::GroupNorm => dispatch_group_norm(runtime, ctx, compiled, tensor, node),
        Op::Rope => dispatch_rope(runtime, ctx, compiled, tensor, node),
        Op::FlashAttnExt => dispatch_flash_attn_ext(runtime, ctx, compiled, tensor, node),
        Op::SsmConv => dispatch_ssm_conv(runtime, ctx, compiled, tensor, node),
        Op::GatedDeltaNet => dispatch_gated_delta_net(runtime, ctx, compiled, tensor, node),
        Op::Im2col => dispatch_im2col(runtime, ctx, compiled, tensor, node),
        Op::Conv2d => dispatch_conv_2d(runtime, ctx, compiled, tensor, node),
        Op::ConvTranspose2d => dispatch_conv_transpose_2d(runtime, ctx, compiled, tensor, node),
        Op::Upscale => dispatch_upscale(runtime, ctx, compiled, tensor, node),
        Op::TimestepEmbedding => dispatch_timestep_embedding(runtime, ctx, compiled, tensor, node),
        Op::MulMat => dispatch_mul_mat(runtime, ctx, compiled, tensor, node),
        Op::MulMatId => dispatch_mul_mat_id(runtime, ctx, compiled, tensor, node),
        Op::Argsort => dispatch_argsort_like(runtime, ctx, compiled, tensor, node, false),
        Op::TopK => dispatch_argsort_like(runtime, ctx, compiled, tensor, node, true),
        Op::Dup | Op::Cpy | Op::Cont => dispatch_cpy(runtime, ctx, compiled, tensor, node),
        Op::Set => dispatch_set(runtime, ctx, compiled, tensor, node),
        other => Err(format!(
            "Metal compiled executor does not support ggml op {} yet",
            other.name()
        )),
    }
}

fn dispatch_concat(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("concat src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("concat src1 {} is invalid", src1_id))?;
    let args = KArgsConcat {
        ne00: i32_dim(src0, 0)?,
        ne01: i32_dim(src0, 1)?,
        ne02: i32_dim(src0, 2)?,
        ne03: i32_dim(src0, 3)?,
        nb00: u64::try_from(src0.nb[0]).map_err(|_| "concat nb00 exceeds u64".to_string())?,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "concat nb01 exceeds u64".to_string())?,
        nb02: u64::try_from(src0.nb[2]).map_err(|_| "concat nb02 exceeds u64".to_string())?,
        nb03: u64::try_from(src0.nb[3]).map_err(|_| "concat nb03 exceeds u64".to_string())?,
        ne10: i32_dim(src1, 0)?,
        ne11: i32_dim(src1, 1)?,
        ne12: i32_dim(src1, 2)?,
        ne13: i32_dim(src1, 3)?,
        nb10: u64::try_from(src1.nb[0]).map_err(|_| "concat nb10 exceeds u64".to_string())?,
        nb11: u64::try_from(src1.nb[1]).map_err(|_| "concat nb11 exceeds u64".to_string())?,
        nb12: u64::try_from(src1.nb[2]).map_err(|_| "concat nb12 exceeds u64".to_string())?,
        nb13: u64::try_from(src1.nb[3]).map_err(|_| "concat nb13 exceeds u64".to_string())?,
        ne0: i32_dim(tensor, 0)?,
        ne1: i32_dim(tensor, 1)?,
        ne2: i32_dim(tensor, 2)?,
        ne3: i32_dim(tensor, 3)?,
        nb0: u64::try_from(tensor.nb[0]).map_err(|_| "concat nb0 exceeds u64".to_string())?,
        nb1: u64::try_from(tensor.nb[1]).map_err(|_| "concat nb1 exceeds u64".to_string())?,
        nb2: u64::try_from(tensor.nb[2]).map_err(|_| "concat nb2 exceeds u64".to_string())?,
        nb3: u64::try_from(tensor.nb[3]).map_err(|_| "concat nb3 exceeds u64".to_string())?,
        dim: tensor.op_param_i32(0),
    };

    // Official ggml_metal_op_concat: nth = min(256, ne0); when rows are short,
    // pack nrptg = min(ceil(256/nth), ne1) rows into one threadgroup.
    let ne0 = tensor.ne[0].max(1) as u64;
    let ne1 = tensor.ne[1].max(1) as u64;
    let nth = ne0.min(256);
    let mut nrptg = 1_u64;
    if nth < 256 {
        nrptg = (256_u64).div_ceil(nth).min(ne1);
        if nrptg.saturating_mul(nth) > 256 {
            nrptg = (256 / nth).max(1);
        }
    }
    let nw0 = ne1.div_ceil(nrptg);
    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, src1_id),
            buffer_ref(compiled, 3, tensor.id),
        ],
        &[],
        MetalSize {
            width: nw0,
            height: tensor.ne[2].max(1) as u64,
            depth: tensor.ne[3].max(1) as u64,
        },
        MetalSize {
            width: nth,
            height: nrptg,
            depth: 1,
        },
    )
}

fn dispatch_add_id(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let ids_id = tensor_src(tensor, 2)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("add_id src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("add_id src1 {} is invalid", src1_id))?;
    let ids = ctx
        .tensor(ids_id)
        .ok_or_else(|| format!("add_id ids {} is invalid", ids_id))?;
    let args = KArgsAddId {
        ne0: i64_dim(src0, 0)?,
        ne1: i64_dim(src0, 1)?,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "add_id nb01 exceeds u64".to_string())?,
        nb02: u64::try_from(src0.nb[2]).map_err(|_| "add_id nb02 exceeds u64".to_string())?,
        nb11: u64::try_from(src1.nb[1]).map_err(|_| "add_id nb11 exceeds u64".to_string())?,
        nb21: u64::try_from(ids.nb[1]).map_err(|_| "add_id nb21 exceeds u64".to_string())?,
    };
    let nth = std::cmp::min(
        stage.pipeline.max_threads_per_threadgroup.max(1),
        src0.ne[0].max(1) as u64,
    );

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, src1_id),
            buffer_ref(compiled, 3, ids_id),
            buffer_ref(compiled, 4, tensor.id),
        ],
        &[],
        MetalSize {
            width: src0.ne[1].max(1) as u64,
            height: src0.ne[2].max(1) as u64,
            depth: 1,
        },
        MetalSize {
            width: nth,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_get_rows(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("get_rows src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("get_rows src1 {} is invalid", src1_id))?;
    let src0_shape = shape4(src0)?;
    let src1_shape = shape4(src1)?;
    let dst_shape = shape4(tensor)?;

    let is_quantized = !matches!(
        src0.desc.ty,
        TensorType::F32 | TensorType::F16 | TensorType::BF16 | TensorType::I32
    );
    let ne00t = if is_quantized {
        src0_shape.ne[0] / 16
    } else {
        src0_shape.ne[0]
    };
    let args = KArgsGetRows {
        ne00t,
        ne00: src0_shape.ne[0],
        nb01: src0_shape.nb[1],
        nb02: src0_shape.nb[2],
        nb03: src0_shape.nb[3],
        ne10: src1_shape.ne[0],
        nb10: src1_shape.nb[0],
        nb11: src1_shape.nb[1],
        nb12: src1_shape.nb[2],
        nb1: dst_shape.nb[1],
        nb2: dst_shape.nb[2],
        nb3: dst_shape.nb[3],
    };

    let nth = std::cmp::min(
        args.ne00t.max(1) as u64,
        stage.pipeline.max_threads_per_threadgroup.max(1),
    );
    let nw0 = ((args.ne00t.max(1) as u64) + nth - 1) / nth;

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, src1_id),
            buffer_ref(compiled, 3, tensor.id),
        ],
        &[],
        MetalSize {
            width: nw0 * (src1_shape.ne[0] as u64),
            height: src1_shape.ne[1] as u64,
            depth: src1_shape.ne[2] as u64,
        },
        MetalSize {
            width: nth,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_set_rows(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("set_rows src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("set_rows src1 {} is invalid", src1_id))?;

    let nk0 = i32::try_from(
        src0.ne[0]
            / i64::try_from(ggml_blck_size_for_type(tensor.desc.ty))
                .map_err(|_| "set_rows block size exceeds i64".to_string())?,
    )
    .map_err(|_| "set_rows nk0 exceeds i32".to_string())?;
    let ne01 = i32_dim(src0, 1)?;
    let ne02 = i32_dim(src0, 2)?;
    let ne03 = i32_dim(src0, 3)?;
    let ne11 = i32_dim(src1, 1)?;
    let ne12 = i32_dim(src1, 2)?;
    let args = KArgsSetRows {
        nk0,
        ne01,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "set_rows nb01 exceeds u64".to_string())?,
        nb02: u64::try_from(src0.nb[2]).map_err(|_| "set_rows nb02 exceeds u64".to_string())?,
        nb03: u64::try_from(src0.nb[3]).map_err(|_| "set_rows nb03 exceeds u64".to_string())?,
        ne11,
        ne12,
        nb10: u64::try_from(src1.nb[0]).map_err(|_| "set_rows nb10 exceeds u64".to_string())?,
        nb11: u64::try_from(src1.nb[1]).map_err(|_| "set_rows nb11 exceeds u64".to_string())?,
        nb12: u64::try_from(src1.nb[2]).map_err(|_| "set_rows nb12 exceeds u64".to_string())?,
        nb1: u64::try_from(tensor.nb[1]).map_err(|_| "set_rows nb1 exceeds u64".to_string())?,
        nb2: u64::try_from(tensor.nb[2]).map_err(|_| "set_rows nb2 exceeds u64".to_string())?,
        nb3: u64::try_from(tensor.nb[3]).map_err(|_| "set_rows nb3 exceeds u64".to_string())?,
    };

    let max_threads = stage.pipeline.max_threads_per_threadgroup.max(1);
    let mut nth = 32_u64;
    while nth < (nk0.max(1) as u64) && nth < max_threads {
        nth *= 2;
    }

    let mut nrptg = 1_u64;
    if nth > nk0.max(1) as u64 {
        nrptg = nth.div_ceil(nk0.max(1) as u64);
        nth = nk0.max(1) as u64;
        if nrptg
            .checked_mul(nth)
            .ok_or_else(|| "set_rows threads per tg overflow".to_string())?
            > max_threads
        {
            nrptg = nrptg.saturating_sub(1).max(1);
        }
    }
    nth = nth.min(nk0.max(1) as u64);

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, src1_id),
            buffer_ref(compiled, 3, tensor.id),
        ],
        &[],
        MetalSize {
            width: (ne01.max(1) as u64).div_ceil(nrptg),
            height: ne02.max(1) as u64,
            depth: ne03.max(1) as u64,
        },
        MetalSize {
            width: nth,
            height: nrptg,
            depth: 1,
        },
    )
}

fn dispatch_bin(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("binary src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("binary src1 {} is invalid", src1_id))?;
    let src0_shape = shape4(src0)?;
    let src1_shape = shape4(src1)?;
    // The result is packed even when src0 is a strided view.
    let dst_shape = shape4(tensor)?;

    for d in 0..4 {
        let b = src1_shape.ne[d];
        let a = src0_shape.ne[d];
        if b != 1 && b != a {
            let dst_name = tensor.name().unwrap_or("<unnamed>");
            let src0_name = src0.name().unwrap_or("<unnamed>");
            let src1_name = src1.name().unwrap_or("<unnamed>");
            return Err(format!(
                "binary broadcast mismatch at dim {}: lhs={}, rhs={} (dst={} src0={} src1={})",
                d, a, b, dst_name, src0_name, src1_name
            ));
        }
    }

    let is_c4 = src0_shape.ne[0] % 4 == 0 && src1_shape.ne[0] % 4 == 0;
    let is_rb = stage.cnt;

    let mut args = KArgsBin {
        ne00: src0_shape.ne[0],
        ne01: src0_shape.ne[1],
        ne02: src0_shape.ne[2],
        ne03: src0_shape.ne[3],
        nb00: src0_shape.nb[0],
        nb01: src0_shape.nb[1],
        nb02: src0_shape.nb[2],
        nb03: src0_shape.nb[3],
        ne10: src1_shape.ne[0],
        ne11: src1_shape.ne[1],
        ne12: src1_shape.ne[2],
        ne13: src1_shape.ne[3],
        nb10: src1_shape.nb[0],
        nb11: src1_shape.nb[1],
        nb12: src1_shape.nb[2],
        nb13: src1_shape.nb[3],
        ne0: src0_shape.ne[0],
        ne1: src0_shape.ne[1],
        ne2: src0_shape.ne[2],
        ne3: src0_shape.ne[3],
        nb0: dst_shape.nb[0],
        nb1: dst_shape.nb[1],
        nb2: dst_shape.nb[2],
        nb3: dst_shape.nb[3],
        offs: 0,
        o1: [0u64; 8],
    };

    // Official ggml_metal_op_bin: bind src1's Metal buffer at offset 0 and
    // address each fused addend via o1[j] (ggml-metal-ops.cpp:3507-3536).
    let src1_binding = binding(compiled, src1_id)?;
    let (src1_buffer, src1_off) = resolve_buffer_offset(compiled, src1_binding.offset_bytes);
    args.o1[0] = src1_off as u64;
    for (i, &fuse_id) in node.fuse_src_ids.iter().enumerate() {
        let slot = i + 1;
        if slot >= args.o1.len() {
            return Err("binary ADD fuse exceeds o1 slots".to_string());
        }
        let fuse_binding = binding(compiled, fuse_id)?;
        let (fuse_buffer, fuse_off) = resolve_buffer_offset(compiled, fuse_binding.offset_bytes);
        if !std::ptr::eq(fuse_buffer.as_id(), src1_buffer.as_id()) {
            return Err(format!(
                "binary ADD fuse src1 {} is not in the same Metal buffer as {}",
                fuse_id, src1_id
            ));
        }
        args.o1[slot] = fuse_off as u64;
    }
    let dst_id = node.output_id;

    if is_c4 {
        args.ne00 /= 4;
        args.ne10 /= 4;
        args.ne0 /= 4;
    }

    let (threadgroups, threads_per_threadgroup) = if is_rb {
        (
            MetalSize {
                width: args.ne0.max(1) as u64,
                height: nrows(&src0_shape) as u64,
                depth: 1,
            },
            MetalSize {
                width: 1,
                height: 1,
                depth: 1,
            },
        )
    } else {
        let nth_max = std::cmp::min(256u64, stage.pipeline.max_threads_per_threadgroup).max(1);
        let mut nth = 1u64;
        while 2 * nth < args.ne0 as u64 && nth < nth_max {
            nth *= 2;
        }
        (
            MetalSize {
                width: src0_shape.ne[1] as u64,
                height: src0_shape.ne[2] as u64,
                depth: src0_shape.ne[3] as u64,
            },
            MetalSize {
                width: nth,
                height: 1,
                depth: 1,
            },
        )
    };

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            MetalBufferBindingRef {
                index: 2,
                buffer: src1_buffer,
                offset_bytes: 0,
            },
            buffer_ref(compiled, 3, dst_id),
        ],
        &[],
        threadgroups,
        threads_per_threadgroup,
    )
}

fn dispatch_unary(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("unary src0 {} is invalid", src0_id))?;
    let src0_shape = shape4(src0)?;
    let dst_shape = shape4(tensor)?;

    let mut args = KArgsUnary {
        ne00: src0_shape.ne[0],
        ne01: src0_shape.ne[1],
        ne02: src0_shape.ne[2],
        ne03: src0_shape.ne[3],
        nb00: src0_shape.nb[0],
        nb01: src0_shape.nb[1],
        nb02: src0_shape.nb[2],
        nb03: src0_shape.nb[3],
        ne0: dst_shape.ne[0],
        ne1: dst_shape.ne[1],
        ne2: dst_shape.ne[2],
        ne3: dst_shape.ne[3],
        nb0: dst_shape.nb[0],
        nb1: dst_shape.nb[1],
        nb2: dst_shape.nb[2],
        nb3: dst_shape.nb[3],
        slope: tensor.op_param_f32(0),
        scale: tensor.op_param_f32(1),
        bias: tensor.op_param_f32(2),
        val: tensor.op_param_f32(3),
        min: tensor.op_param_f32(4),
        max: tensor.op_param_f32(5),
    };

    if stage.c4 {
        args.ne00 /= 4;
        args.ne0 /= 4;
    }

    let (threadgroups, threads_per_threadgroup) = if stage.cnt {
        let n = if stage.c4 {
            src0_shape.numel / 4
        } else {
            src0_shape.numel
        };
        (
            MetalSize {
                width: n as u64,
                height: 1,
                depth: 1,
            },
            MetalSize {
                width: 1,
                height: 1,
                depth: 1,
            },
        )
    } else {
        let nth_max = std::cmp::min(256u64, stage.pipeline.max_threads_per_threadgroup).max(1);
        let mut nth = 1u64;
        while 2 * nth < args.ne0 as u64 && nth < nth_max {
            nth *= 2;
        }
        // The non-flat unary kernel does NOT loop over ne0: it decomposes
        // tgpig.x into (ne0-chunk k0, row i01) and each threadgroup covers
        // exactly ntg.x elements of one row. The grid's x dimension must
        // therefore span ne01 * ceil(ne0 / nth) — with just ne01, everything
        // past a row's first nth elements is silently never written.
        let ne0_chunks = (args.ne0.max(1) as u64).div_ceil(nth);
        (
            MetalSize {
                width: (src0_shape.ne[1] as u64) * ne0_chunks,
                height: src0_shape.ne[2] as u64,
                depth: src0_shape.ne[3] as u64,
            },
            MetalSize {
                width: nth,
                height: 1,
                depth: 1,
            },
        )
    };

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, tensor.id),
        ],
        &[],
        threadgroups,
        threads_per_threadgroup,
    )
}

fn dispatch_glu(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src_opt(tensor, 1);
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("glu src0 {} is invalid", src0_id))?;
    let src1 = if let Some(src1_id) = src1_id {
        Some(
            ctx.tensor(src1_id)
                .ok_or_else(|| format!("glu src1 {} is invalid", src1_id))?,
        )
    } else {
        None
    };
    if let Some(src1) = src1.as_ref() {
        if src0.ne != src1.ne {
            return Err(format!(
                "glu split shape mismatch: src0={:?} src1={:?}",
                src0.ne, src1.ne
            ));
        }
    }

    let swapped = tensor.op_param_i32(1) != 0;
    let i00 = if swapped { i32_dim(tensor, 0)? } else { 0 };
    let i10 = if swapped { 0 } else { i32_dim(tensor, 0)? };
    let args = KArgsGlu {
        ne00: i32_dim(src0, 0)?,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "glu nb01 exceeds u64".to_string())?,
        ne10: if let Some(src1) = src1.as_ref() {
            i32_dim(src1, 0)?
        } else {
            i32_dim(src0, 0)?
        },
        nb11: if let Some(src1) = src1.as_ref() {
            u64::try_from(src1.nb[1]).map_err(|_| "glu nb11 exceeds u64".to_string())?
        } else {
            u64::try_from(src0.nb[1]).map_err(|_| "glu nb01 exceeds u64".to_string())?
        },
        ne0: i32_dim(tensor, 0)?,
        nb1: u64::try_from(tensor.nb[1]).map_err(|_| "glu nb1 exceeds u64".to_string())?,
        i00: if src1.is_some() { 0 } else { i00 },
        i10: if src1.is_some() { 0 } else { i10 },
        alpha: tensor.op_param_f32(2),
        limit: tensor.op_param_f32(3),
    };
    let nth = std::cmp::min(
        stage.pipeline.max_threads_per_threadgroup.max(1),
        (i32_dim(src0, 0)? / 2).max(1) as u64,
    );

    let mut buffers = vec![buffer_ref(compiled, 1, src0_id)];
    if let Some(src1_id) = src1_id {
        buffers.push(buffer_ref(compiled, 2, src1_id));
    } else {
        buffers.push(buffer_ref(compiled, 2, src0_id));
    }
    buffers.push(buffer_ref(compiled, 3, tensor.id));

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &buffers,
        &[],
        MetalSize {
            width: src0.nrows().max(1) as u64,
            height: 1,
            depth: 1,
        },
        MetalSize {
            width: nth,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_cumsum(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let aux_stage = stage_kind(node, MetalStageKind::Aux, tensor.op)?;
    let main_stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("cumsum src0 {} is invalid", src0_id))?;
    let src0_layout = Layout4::from_tensor(src0)?;

    let mut nth = 1_i64;
    while nth < src0_layout.ne[0]
        && 2 * nth
            <= i64::try_from(aux_stage.pipeline.max_threads_per_threadgroup).unwrap_or(i64::MAX)
    {
        nth *= 2;
    }
    let net0 = (src0_layout.ne[0] + nth - 1) / nth;
    let net1 = src0_layout.ne[1];
    let net2 = src0_layout.ne[2];
    let net3 = src0_layout.ne[3];
    let nbt0 = std::mem::size_of::<f32>() as u64;
    let nbt1 = u64::try_from(net0).map_err(|_| "cumsum net0 exceeds u64".to_string())? * nbt0;
    let nbt2 = u64::try_from(net1).map_err(|_| "cumsum net1 exceeds u64".to_string())? * nbt1;
    let nbt3 = u64::try_from(net2).map_err(|_| "cumsum net2 exceeds u64".to_string())? * nbt2;
    let smem = ggml_pad(32 * std::mem::size_of::<f32>(), 16);

    let tail_buf = resolve_tail_buffer(compiled)?;
    let dst_ref = buffer_ref(compiled, 3, tensor.id);
    let tmp_ref = tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 2, 0)?;
    let blk_args = KArgsCumsumBlk {
        ne00: src0_layout.ne[0],
        ne01: src0_layout.ne[1],
        ne02: src0_layout.ne[2],
        ne03: src0_layout.ne[3],
        nb00: src0_layout.nb[0],
        nb01: src0_layout.nb[1],
        nb02: src0_layout.nb[2],
        nb03: src0_layout.nb[3],
        net0,
        net1,
        net2,
        net3,
        nbt0,
        nbt1,
        nbt2,
        nbt3,
        outb: src0_layout.ne[0] > nth,
    };
    runtime.dispatch_compute(
        &aux_stage.pipeline,
        bytes_of(&blk_args),
        &[
            buffer_ref(compiled, 1, src0_id),
            tmp_ref.clone(),
            dst_ref.clone(),
        ],
        &[(0, smem)],
        MetalSize {
            width: u64::try_from(net0 * src0_layout.ne[1])
                .map_err(|_| "cumsum blk width exceeds u64".to_string())?,
            height: u64::try_from(src0_layout.ne[2])
                .map_err(|_| "cumsum blk height exceeds u64".to_string())?,
            depth: u64::try_from(src0_layout.ne[3])
                .map_err(|_| "cumsum blk depth exceeds u64".to_string())?,
        },
        MetalSize {
            width: u64::try_from(nth).map_err(|_| "cumsum nth exceeds u64".to_string())?,
            height: 1,
            depth: 1,
        },
    )?;

    if src0_layout.ne[0] > nth {
        let tmp_blk_args = KArgsCumsumBlk {
            ne00: net0,
            ne01: net1,
            ne02: net2,
            ne03: net3,
            nb00: nbt0,
            nb01: nbt1,
            nb02: nbt2,
            nb03: nbt3,
            net0,
            net1,
            net2,
            net3,
            nbt0,
            nbt1,
            nbt2,
            nbt3,
            outb: false,
        };
        runtime.dispatch_compute(
            &aux_stage.pipeline,
            bytes_of(&tmp_blk_args),
            &[tmp_ref.clone(), tmp_ref.clone(), tmp_ref.clone()],
            &[(0, smem)],
            MetalSize {
                width: u64::try_from(net1)
                    .map_err(|_| "cumsum tmp width exceeds u64".to_string())?,
                height: u64::try_from(net2)
                    .map_err(|_| "cumsum tmp height exceeds u64".to_string())?,
                depth: u64::try_from(net3)
                    .map_err(|_| "cumsum tmp depth exceeds u64".to_string())?,
            },
            MetalSize {
                width: u64::try_from(nth).map_err(|_| "cumsum nth exceeds u64".to_string())?,
                height: 1,
                depth: 1,
            },
        )?;

        let add_args = KArgsCumsumAdd {
            ne00: src0_layout.ne[0],
            ne01: src0_layout.ne[1],
            ne02: src0_layout.ne[2],
            ne03: src0_layout.ne[3],
            nb00: src0_layout.nb[0],
            nb01: src0_layout.nb[1],
            nb02: src0_layout.nb[2],
            nb03: src0_layout.nb[3],
            net0,
            net1,
            net2,
            net3,
            nbt0,
            nbt1,
            nbt2,
            nbt3,
        };
        runtime.dispatch_compute(
            &main_stage.pipeline,
            bytes_of(&add_args),
            &[tmp_ref, buffer_ref(compiled, 2, tensor.id)],
            &[],
            MetalSize {
                width: u64::try_from(net0 * src0_layout.ne[1])
                    .map_err(|_| "cumsum add width exceeds u64".to_string())?,
                height: u64::try_from(src0_layout.ne[2])
                    .map_err(|_| "cumsum add height exceeds u64".to_string())?,
                depth: u64::try_from(src0_layout.ne[3])
                    .map_err(|_| "cumsum add depth exceeds u64".to_string())?,
            },
            MetalSize {
                width: u64::try_from(nth).map_err(|_| "cumsum nth exceeds u64".to_string())?,
                height: 1,
                depth: 1,
            },
        )?;
    }

    Ok(())
}

fn dispatch_diag(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("diag src0 {} is invalid", src0_id))?;
    let src0_shape = shape4(src0)?;
    let dst_shape = shape4(tensor)?;
    let args = KArgsDiag {
        ne00: src0_shape.ne[0],
        ne01: src0_shape.ne[1],
        ne02: src0_shape.ne[2],
        ne03: src0_shape.ne[3],
        nb00: src0_shape.nb[0],
        nb01: src0_shape.nb[1],
        nb02: src0_shape.nb[2],
        nb03: src0_shape.nb[3],
        ne0: dst_shape.ne[0],
        ne1: dst_shape.ne[1],
        ne2: dst_shape.ne[2],
        ne3: dst_shape.ne[3],
        nb0: dst_shape.nb[0],
        nb1: dst_shape.nb[1],
        nb2: dst_shape.nb[2],
        nb3: dst_shape.nb[3],
    };
    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, tensor.id),
        ],
        &[],
        MetalSize {
            width: dst_shape.ne[1].max(1) as u64,
            height: dst_shape.ne[2].max(1) as u64,
            depth: dst_shape.ne[3].max(1) as u64,
        },
        MetalSize {
            width: 32,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_pad(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("pad src0 {} is invalid", src0_id))?;
    let src0_layout = Layout4::from_tensor(src0)?;
    let dst_layout = Layout4::from_tensor(tensor)?;
    let args = KArgsPad {
        ne00: src0_layout.ne[0],
        ne01: src0_layout.ne[1],
        ne02: src0_layout.ne[2],
        ne03: src0_layout.ne[3],
        nb00: src0_layout.nb[0],
        nb01: src0_layout.nb[1],
        nb02: src0_layout.nb[2],
        nb03: src0_layout.nb[3],
        ne0: dst_layout.ne[0],
        ne1: dst_layout.ne[1],
        ne2: dst_layout.ne[2],
        ne3: dst_layout.ne[3],
        nb0: dst_layout.nb[0],
        nb1: dst_layout.nb[1],
        nb2: dst_layout.nb[2],
        nb3: dst_layout.nb[3],
    };
    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, tensor.id),
        ],
        &[],
        MetalSize {
            width: u64::try_from(dst_layout.ne[1])
                .map_err(|_| "pad width exceeds u64".to_string())?,
            height: u64::try_from(dst_layout.ne[2])
                .map_err(|_| "pad height exceeds u64".to_string())?,
            depth: u64::try_from(dst_layout.ne[3])
                .map_err(|_| "pad depth exceeds u64".to_string())?,
        },
        MetalSize {
            width: u64::try_from(std::cmp::min(1024_i64, dst_layout.ne[0].max(1)))
                .map_err(|_| "pad nth exceeds u64".to_string())?,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_tri(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("tri src0 {} is invalid", src0_id))?;
    let src0_shape = shape4(src0)?;
    let dst_shape = shape4(tensor)?;
    let args = KArgsTri {
        ne00: src0_shape.ne[0],
        ne01: src0_shape.ne[1],
        ne02: src0_shape.ne[2],
        ne03: src0_shape.ne[3],
        nb00: src0_shape.nb[0],
        nb01: src0_shape.nb[1],
        nb02: src0_shape.nb[2],
        nb03: src0_shape.nb[3],
        ne0: dst_shape.ne[0],
        ne1: dst_shape.ne[1],
        ne2: dst_shape.ne[2],
        ne3: dst_shape.ne[3],
        nb0: dst_shape.nb[0],
        nb1: dst_shape.nb[1],
        nb2: dst_shape.nb[2],
        nb3: dst_shape.nb[3],
    };
    let max_threads = i32::try_from(stage.pipeline.max_threads_per_threadgroup)
        .map_err(|_| "tri max_threads exceeds i32".to_string())?;
    let mut nth = 32_i32;
    while nth < src0_shape.ne[0] && nth < max_threads {
        nth *= 2;
    }
    nth = nth.min(max_threads).min(src0_shape.ne[0].max(1));
    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, tensor.id),
        ],
        &[],
        MetalSize {
            width: src0_shape.ne[1].max(1) as u64,
            height: src0_shape.ne[2].max(1) as u64,
            depth: src0_shape.ne[3].max(1) as u64,
        },
        MetalSize {
            width: nth as u64,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_solve_tri(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("solve_tri src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("solve_tri src1 {} is invalid", src1_id))?;
    let src0_shape = shape4(src0)?;
    let src1_shape = shape4(src1)?;
    let dst_shape = shape4(tensor)?;
    let args = KArgsSolveTri {
        ne00: src0_shape.ne[0],
        ne01: src0_shape.ne[1],
        ne02: src0_shape.ne[2],
        ne03: src0_shape.ne[3],
        nb00: src0_shape.nb[0],
        nb01: src0_shape.nb[1],
        nb02: src0_shape.nb[2],
        nb03: src0_shape.nb[3],
        ne10: src1_shape.ne[0],
        ne11: src1_shape.ne[1],
        ne12: src1_shape.ne[2],
        ne13: src1_shape.ne[3],
        nb10: src1_shape.nb[0],
        nb11: src1_shape.nb[1],
        nb12: src1_shape.nb[2],
        nb13: src1_shape.nb[3],
        ne0: dst_shape.ne[0],
        ne1: dst_shape.ne[1],
        ne2: dst_shape.ne[2],
        ne3: dst_shape.ne[3],
        nb0: dst_shape.nb[0],
        nb1: dst_shape.nb[1],
        nb2: dst_shape.nb[2],
        nb3: dst_shape.nb[3],
    };
    let nsg = 8_u64;
    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, src1_id),
            buffer_ref(compiled, 3, tensor.id),
        ],
        &[(0, stage.pipeline.smem_bytes)],
        MetalSize {
            width: ((src1_shape.ne[0].max(1) as u64) + nsg - 1) / nsg,
            height: src0_shape.ne[2].max(1) as u64,
            depth: src0_shape.ne[3].max(1) as u64,
        },
        MetalSize {
            width: 32,
            height: nsg,
            depth: 1,
        },
    )
}

fn dispatch_repeat(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("repeat src0 {} is invalid", src0_id))?;
    let src0_shape = shape4(src0)?;
    let dst_shape = shape4(tensor)?;

    let args = KArgsRepeat {
        ne00: src0_shape.ne[0],
        ne01: src0_shape.ne[1],
        ne02: src0_shape.ne[2],
        ne03: src0_shape.ne[3],
        nb00: src0_shape.nb[0],
        nb01: src0_shape.nb[1],
        nb02: src0_shape.nb[2],
        nb03: src0_shape.nb[3],
        ne0: dst_shape.ne[0],
        ne1: dst_shape.ne[1],
        ne2: dst_shape.ne[2],
        ne3: dst_shape.ne[3],
        nb0: dst_shape.nb[0],
        nb1: dst_shape.nb[1],
        nb2: dst_shape.nb[2],
        nb3: dst_shape.nb[3],
    };

    let nth_max = std::cmp::min(256u64, stage.pipeline.max_threads_per_threadgroup).max(1);
    let mut nth = 1u64;
    while 2 * nth < args.ne0 as u64 && nth < nth_max {
        nth *= 2;
    }

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, tensor.id),
        ],
        &[],
        MetalSize {
            width: dst_shape.ne[1] as u64,
            height: dst_shape.ne[2] as u64,
            depth: dst_shape.ne[3] as u64,
        },
        MetalSize {
            width: nth,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_soft_max(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src_opt(tensor, 1);
    let src2_id = tensor_src_opt(tensor, 2);
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("soft_max src0 {} is invalid", src0_id))?;
    let src1 = src1_id
        .map(|id| {
            ctx.tensor(id)
                .ok_or_else(|| format!("soft_max src1 {} is invalid", id))
        })
        .transpose()?;

    let scale = tensor.op_param_f32(0);
    let max_bias = tensor.op_param_f32(1);
    let n_head = src0.ne[2].max(1) as u32;
    let n_head_log2 = if n_head <= 1 {
        1_i32
    } else {
        let p = (u32::BITS - 1) - n_head.leading_zeros();
        (1u32 << p) as i32
    };
    let m0 = if max_bias != 0.0 {
        (2.0f32).powf(-(max_bias) / (n_head_log2 as f32))
    } else {
        1.0
    };
    let m1 = if max_bias != 0.0 {
        (2.0f32).powf(-(max_bias / 2.0) / (n_head_log2 as f32))
    } else {
        1.0
    };

    let src1_shape = src1.map(shape4).transpose()?.unwrap_or_default();
    let args = KArgsSoftMax {
        ne00: i32_dim(src0, 0)?,
        ne01: i32_dim(src0, 1)?,
        ne02: i32_dim(src0, 2)?,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "soft_max nb01 exceeds u64".to_string())?,
        nb02: u64::try_from(src0.nb[2]).map_err(|_| "soft_max nb02 exceeds u64".to_string())?,
        nb03: u64::try_from(src0.nb[3]).map_err(|_| "soft_max nb03 exceeds u64".to_string())?,
        ne11: src1_shape.ne[1],
        ne12: src1_shape.ne[2],
        ne13: src1_shape.ne[3],
        nb11: src1_shape.nb[1],
        nb12: src1_shape.nb[2],
        nb13: src1_shape.nb[3],
        nb1: u64::try_from(tensor.nb[1]).map_err(|_| "soft_max nb1 exceeds u64".to_string())?,
        nb2: u64::try_from(tensor.nb[2]).map_err(|_| "soft_max nb2 exceeds u64".to_string())?,
        nb3: u64::try_from(tensor.nb[3]).map_err(|_| "soft_max nb3 exceeds u64".to_string())?,
        scale,
        max_bias,
        m0,
        m1,
        n_head_log2,
    };

    let mut nth = 32_u64;
    let limit = if stage.c4 {
        (src0.ne[0] / 4).max(1) as u64
    } else {
        src0.ne[0].max(1) as u64
    };
    while nth < limit
        && nth
            .checked_mul(src0.ne[1].max(1) as u64)
            .and_then(|v| v.checked_mul(src0.ne[2].max(1) as u64))
            .and_then(|v| v.checked_mul(src0.ne[3].max(1) as u64))
            .unwrap_or(u64::MAX)
            < 256
    {
        nth *= 2;
    }
    nth = nth.min(stage.pipeline.max_threads_per_threadgroup.max(1));

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            src1_id
                .map(|id| buffer_ref(compiled, 2, id))
                .unwrap_or_else(|| buffer_ref(compiled, 2, src0_id)),
            src2_id
                .map(|id| buffer_ref(compiled, 3, id))
                .unwrap_or_else(|| buffer_ref(compiled, 3, src0_id)),
            buffer_ref(compiled, 4, tensor.id),
        ],
        &[(0, stage.pipeline.smem_bytes)],
        MetalSize {
            width: src0.ne[1].max(1) as u64,
            height: src0.ne[2].max(1) as u64,
            depth: src0.ne[3].max(1) as u64,
        },
        MetalSize {
            width: nth.max(1),
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_sum_rows(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("sum_rows src0 {} is invalid", src0_id))?;

    let mut args = KArgsSumRows {
        ne00: src0.ne[0],
        ne01: src0.ne[1],
        ne02: src0.ne[2],
        ne03: src0.ne[3],
        nb00: u64::try_from(src0.nb[0]).map_err(|_| "sum_rows nb00 exceeds u64".to_string())?,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "sum_rows nb01 exceeds u64".to_string())?,
        nb02: u64::try_from(src0.nb[2]).map_err(|_| "sum_rows nb02 exceeds u64".to_string())?,
        nb03: u64::try_from(src0.nb[3]).map_err(|_| "sum_rows nb03 exceeds u64".to_string())?,
        ne0: tensor.ne[0],
        ne1: tensor.ne[1],
        ne2: tensor.ne[2],
        ne3: tensor.ne[3],
        nb0: u64::try_from(tensor.nb[0]).map_err(|_| "sum_rows nb0 exceeds u64".to_string())?,
        nb1: u64::try_from(tensor.nb[1]).map_err(|_| "sum_rows nb1 exceeds u64".to_string())?,
        nb2: u64::try_from(tensor.nb[2]).map_err(|_| "sum_rows nb2 exceeds u64".to_string())?,
        nb3: u64::try_from(tensor.nb[3]).map_err(|_| "sum_rows nb3 exceeds u64".to_string())?,
    };

    if stage.c4 {
        args.ne00 /= 4;
        args.ne0 /= 4;
    }

    let max_threads = stage.pipeline.max_threads_per_threadgroup.max(1);
    let mut nth = 32_u64;
    while nth < (args.ne00.max(1) as u64) && nth < max_threads {
        nth *= 2;
    }
    nth = nth.min(max_threads).min(args.ne00.max(1) as u64);

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, tensor.id),
        ],
        &[(0, stage.pipeline.smem_bytes)],
        MetalSize {
            width: src0.ne[1].max(1) as u64,
            height: src0.ne[2].max(1) as u64,
            depth: src0.ne[3].max(1) as u64,
        },
        MetalSize {
            width: nth,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_norm(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
    rms: bool,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("norm src0 {} is invalid", src0_id))?;
    let src0_shape = shape4(src0)?;
    let output = ctx.tensor(node.output_id).ok_or_else(|| {
        format!(
            "norm fused dst {} is invalid",
            node.output_id
        )
    })?;
    let dst_shape = shape4(output)?;
    let is_c4 = src0_shape.ne[0] % 4 == 0;
    let ne00_t = if is_c4 {
        src0_shape.ne[0] / 4
    } else {
        src0_shape.ne[0]
    };
    // Official ggml_metal_kargs_norm: slot 0 is src0, slot 1 is fused MUL
    // src1, slot 2 is fused ADD src1. Unfused slots keep src0 extents so
    // the shader's % nef* is never modulo-by-zero.
    let mut nef1 = [src0_shape.ne[1]; 3];
    let mut nef2 = [src0_shape.ne[2]; 3];
    let mut nef3 = [src0_shape.ne[3]; 3];
    let mut nbf1 = [src0_shape.nb[1]; 3];
    let mut nbf2 = [src0_shape.nb[2]; 3];
    let mut nbf3 = [src0_shape.nb[3]; 3];
    let mut fuse_ids = [src0_id, src0_id];
    for (slot, &fuse_id) in node.fuse_src_ids.iter().take(2).enumerate() {
        let fuse = ctx.tensor(fuse_id).ok_or_else(|| {
            format!("norm fused src{} {} is invalid", slot, fuse_id)
        })?;
        let fuse_shape = shape4(fuse)?;
        nef1[slot + 1] = fuse_shape.ne[1];
        nef2[slot + 1] = fuse_shape.ne[2];
        nef3[slot + 1] = fuse_shape.ne[3];
        nbf1[slot + 1] = fuse_shape.nb[1];
        nbf2[slot + 1] = fuse_shape.nb[2];
        nbf3[slot + 1] = fuse_shape.nb[3];
        fuse_ids[slot] = fuse_id;
    }
    let args = KArgsNorm {
        ne00: src0_shape.ne[0],
        ne00_t,
        nb1: dst_shape.nb[1],
        nb2: dst_shape.nb[2],
        nb3: dst_shape.nb[3],
        eps: tensor.op_param_f32(0),
        nef1,
        nef2,
        nef3,
        nbf1,
        nbf2,
        nbf3,
    };

    let mut nth = 32u64;
    let nth_max = stage.pipeline.max_threads_per_threadgroup.max(1);
    while nth < args.ne00_t as u64 && nth < nth_max {
        nth *= 2;
    }
    nth = std::cmp::min(nth, nth_max);
    nth = std::cmp::min(nth, args.ne00_t.max(1) as u64);

    let buffers = if rms || tensor.op == Op::RmsNorm || tensor.op == Op::Norm {
        vec![
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, fuse_ids[0]),
            buffer_ref(compiled, 3, fuse_ids[1]),
            buffer_ref(compiled, 4, node.output_id),
        ]
    } else {
        unreachable!()
    };

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &buffers,
        &[(0, stage.pipeline.smem_bytes)],
        MetalSize {
            width: src0_shape.ne[1] as u64,
            height: src0_shape.ne[2] as u64,
            depth: src0_shape.ne[3] as u64,
        },
        MetalSize {
            width: nth,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_l2_norm(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("l2_norm src0 {} is invalid", src0_id))?;
    if !src0.is_contiguous_rows() {
        return Err("l2_norm currently requires contiguous-row input".to_string());
    }

    let mut args = KArgsL2Norm {
        ne00: i32_dim(src0, 0)?,
        ne01: i32_dim(src0, 1)?,
        ne02: i32_dim(src0, 2)?,
        ne03: i32_dim(src0, 3)?,
        nb00: u64::try_from(src0.nb[0]).map_err(|_| "l2_norm nb00 exceeds u64".to_string())?,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "l2_norm nb01 exceeds u64".to_string())?,
        nb02: u64::try_from(src0.nb[2]).map_err(|_| "l2_norm nb02 exceeds u64".to_string())?,
        nb03: u64::try_from(src0.nb[3]).map_err(|_| "l2_norm nb03 exceeds u64".to_string())?,
        ne0: i32_dim(tensor, 0)?,
        ne1: i32_dim(tensor, 1)?,
        ne2: i32_dim(tensor, 2)?,
        ne3: i32_dim(tensor, 3)?,
        nb0: u64::try_from(tensor.nb[0]).map_err(|_| "l2_norm nb0 exceeds u64".to_string())?,
        nb1: u64::try_from(tensor.nb[1]).map_err(|_| "l2_norm nb1 exceeds u64".to_string())?,
        nb2: u64::try_from(tensor.nb[2]).map_err(|_| "l2_norm nb2 exceeds u64".to_string())?,
        nb3: u64::try_from(tensor.nb[3]).map_err(|_| "l2_norm nb3 exceeds u64".to_string())?,
        eps: tensor.op_param_f32(0),
    };
    if stage.c4 {
        args.ne00 /= 4;
        args.ne0 /= 4;
    }

    let mut nth = 32_u64;
    while nth < src0.ne[0].max(1) as u64 && nth < stage.pipeline.max_threads_per_threadgroup {
        nth *= 2;
    }
    nth = nth.min(stage.pipeline.max_threads_per_threadgroup.max(1));

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, tensor.id),
        ],
        &[(0, stage.pipeline.smem_bytes)],
        MetalSize {
            width: src0.ne[1].max(1) as u64,
            height: src0.ne[2].max(1) as u64,
            depth: src0.ne[3].max(1) as u64,
        },
        MetalSize {
            width: nth,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_group_norm(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("group_norm src0 {} is invalid", src0_id))?;
    if src0.desc.ty != TensorType::F32 || tensor.desc.ty != TensorType::F32 {
        return Err("group_norm currently requires f32 input/output".to_string());
    }
    if src0.ne[3] != 1 || tensor.ne[3] != 1 {
        return Err("group_norm currently requires ne[3] == 1".to_string());
    }

    let ngrp = tensor.op_param_i32(0);
    if ngrp <= 0 {
        return Err(format!("group_norm invalid group count {}", ngrp));
    }

    let args = KArgsGroupNorm {
        ne00: src0.ne[0],
        ne01: src0.ne[1],
        ne02: src0.ne[2],
        nb00: u64::try_from(src0.nb[0]).map_err(|_| "group_norm nb00 exceeds u64".to_string())?,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "group_norm nb01 exceeds u64".to_string())?,
        nb02: u64::try_from(src0.nb[2]).map_err(|_| "group_norm nb02 exceeds u64".to_string())?,
        ngrp,
        eps: tensor.op_param_f32(1),
    };

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, tensor.id),
        ],
        &[(0, stage.pipeline.smem_bytes)],
        MetalSize {
            width: ngrp.max(1) as u64,
            height: 1,
            depth: 1,
        },
        MetalSize {
            width: 32u64.min(stage.pipeline.max_threads_per_threadgroup.max(1)),
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_im2col(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("im2col src1 {} is invalid", src1_id))?;
    if src1.desc.ty != TensorType::F32 {
        return Err("im2col currently requires f32 source activations".to_string());
    }
    if !matches!(tensor.desc.ty, TensorType::F32 | TensorType::F16) {
        return Err(format!(
            "im2col currently requires f32/f16 destination, got {}",
            tensor.desc.ty.name()
        ));
    }

    let s0 = tensor.op_param_i32(0);
    let s1 = tensor.op_param_i32(1);
    let p0 = tensor.op_param_i32(2);
    let p1 = tensor.op_param_i32(3);
    let d0 = tensor.op_param_i32(4);
    let d1 = tensor.op_param_i32(5);
    let is_2d = tensor.op_param_i32(6) == 1;

    let n_dim = if is_2d { 3 } else { 2 };
    let ic_dim = if is_2d { 2 } else { 1 };
    let ih = if is_2d { i32_dim(src1, 1)? } else { 1 };
    let iw = i32_dim(src1, 0)?;
    let n = i32_dim(src1, n_dim)?;
    let ic = i32_dim(src1, ic_dim)?;
    let kh = if is_2d {
        i32_dim(
            ctx.tensor(tensor_src(tensor, 0)?)
                .ok_or_else(|| "im2col src0 is invalid".to_string())?,
            1,
        )?
    } else {
        1
    };
    let kw = i32_dim(
        ctx.tensor(tensor_src(tensor, 0)?)
            .ok_or_else(|| "im2col src0 is invalid".to_string())?,
        0,
    )?;
    let oh = if is_2d { i32_dim(tensor, 2)? } else { 1 };
    let ow = i32_dim(tensor, 1)?;
    let chw = ic
        .checked_mul(kh)
        .and_then(|value| value.checked_mul(kw))
        .ok_or_else(|| "im2col chw overflow".to_string())?;

    let ofs0_bytes = src1.nb[n_dim];
    let ofs1_bytes = src1.nb[ic_dim];
    if ofs0_bytes % 4 != 0 || ofs1_bytes % 4 != 0 {
        return Err("im2col requires float-aligned source strides".to_string());
    }

    let args = KArgsIm2col {
        ofs0: u64::try_from(ofs0_bytes / 4).map_err(|_| "im2col ofs0 exceeds u64".to_string())?,
        ofs1: u64::try_from(ofs1_bytes / 4).map_err(|_| "im2col ofs1 exceeds u64".to_string())?,
        iw,
        ih,
        chw,
        s0,
        s1,
        p0,
        p1,
        d0,
        d1,
        n,
        kh,
        kw,
        khw: kh
            .checked_mul(kw)
            .ok_or_else(|| "im2col khw overflow".to_string())?,
    };

    if !is_2d {
        // Pack adjacent column elements with full threadgroups instead of
        // issuing one tiny (kernel-width) group for every channel/sample.
        let elements = (n as u64) * (ow as u64) * (chw as u64);
        let threads = stage.pipeline.max_threads_per_threadgroup.clamp(1, 256);
        return runtime.dispatch_compute(
            &stage.pipeline,
            bytes_of(&args),
            &[
                buffer_ref(compiled, 1, src1_id),
                buffer_ref(compiled, 2, tensor.id),
            ],
            &[],
            MetalSize { width: elements.div_ceil(threads), height: 1, depth: 1 },
            MetalSize { width: threads, height: 1, depth: 1 },
        );
    }

    let kh_kw = u64::try_from(
        i64::from(kh)
            .checked_mul(i64::from(kw))
            .ok_or_else(|| "im2col kh*kw overflow".to_string())?,
    )
    .map_err(|_| "im2col kh*kw exceeds u64".to_string())?;
    let max_threads = stage.pipeline.max_threads_per_threadgroup.max(1);
    if kh_kw == 0 || kh_kw > max_threads {
        return Err(format!(
            "im2col requires kh*kw <= max_threads_per_threadgroup ({} > {})",
            kh_kw, max_threads
        ));
    }
    let ntptg0 = (max_threads / kh_kw).min(n.max(1) as u64).max(1);

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src1_id),
            buffer_ref(compiled, 2, tensor.id),
        ],
        &[],
        MetalSize {
            width: ic.max(1) as u64,
            height: oh.max(1) as u64,
            depth: ow.max(1) as u64,
        },
        MetalSize {
            width: ntptg0,
            height: kh.max(1) as u64,
            depth: kw.max(1) as u64,
        },
    )
}

fn dispatch_conv_2d(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("conv_2d src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("conv_2d src1 {} is invalid", src1_id))?;
    if !src0.is_contiguous() {
        return Err("conv_2d currently requires contiguous weights".to_string());
    }
    if src1.desc.ty != TensorType::F32 || tensor.desc.ty != TensorType::F32 {
        return Err("conv_2d currently requires f32 activations/output".to_string());
    }
    if !matches!(src0.desc.ty, TensorType::F16 | TensorType::F32) {
        return Err(format!(
            "conv_2d currently requires f16/f32 weights, got {}",
            src0.desc.ty.name()
        ));
    }

    let args = KArgsConv2d {
        nb00: u64::try_from(src0.nb[0]).map_err(|_| "conv_2d nb00 exceeds u64".to_string())?,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "conv_2d nb01 exceeds u64".to_string())?,
        nb02: u64::try_from(src0.nb[2]).map_err(|_| "conv_2d nb02 exceeds u64".to_string())?,
        nb03: u64::try_from(src0.nb[3]).map_err(|_| "conv_2d nb03 exceeds u64".to_string())?,
        nb10: u64::try_from(src1.nb[0]).map_err(|_| "conv_2d nb10 exceeds u64".to_string())?,
        nb11: u64::try_from(src1.nb[1]).map_err(|_| "conv_2d nb11 exceeds u64".to_string())?,
        nb12: u64::try_from(src1.nb[2]).map_err(|_| "conv_2d nb12 exceeds u64".to_string())?,
        nb13: u64::try_from(src1.nb[3]).map_err(|_| "conv_2d nb13 exceeds u64".to_string())?,
        nb0: u64::try_from(tensor.nb[0]).map_err(|_| "conv_2d nb0 exceeds u64".to_string())?,
        nb1: u64::try_from(tensor.nb[1]).map_err(|_| "conv_2d nb1 exceeds u64".to_string())?,
        nb2: u64::try_from(tensor.nb[2]).map_err(|_| "conv_2d nb2 exceeds u64".to_string())?,
        nb3: u64::try_from(tensor.nb[3]).map_err(|_| "conv_2d nb3 exceeds u64".to_string())?,
        iw: i32_dim(src1, 0)?,
        ih: i32_dim(src1, 1)?,
        kw: i32_dim(src0, 0)?,
        kh: i32_dim(src0, 1)?,
        ic: i32_dim(src0, 2)?,
        oc: i32_dim(src0, 3)?,
        ow: i32_dim(tensor, 0)?,
        oh: i32_dim(tensor, 1)?,
        n: i32_dim(tensor, 3)?,
        s0: tensor.op_param_i32(0),
        s1: tensor.op_param_i32(1),
        p0: tensor.op_param_i32(2),
        p1: tensor.op_param_i32(3),
        d0: tensor.op_param_i32(4),
        d1: tensor.op_param_i32(5),
    };

    let nth = std::cmp::min(256u64, stage.pipeline.max_threads_per_threadgroup).max(1);
    let n_out = u64::try_from(tensor.nelements())
        .map_err(|_| "conv_2d output size overflow".to_string())?;
    let tg = ((n_out + nth - 1) / nth).max(1);

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, src1_id),
            buffer_ref(compiled, 3, tensor.id),
        ],
        &[],
        MetalSize {
            width: tg,
            height: 1,
            depth: 1,
        },
        MetalSize {
            width: nth,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_conv_transpose_2d(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("conv_transpose_2d src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("conv_transpose_2d src1 {} is invalid", src1_id))?;
    if src1.desc.ty != TensorType::F32 || tensor.desc.ty != TensorType::F32 {
        return Err("conv_transpose_2d currently requires f32 activations/output".to_string());
    }
    if !matches!(src0.desc.ty, TensorType::F16 | TensorType::F32) {
        return Err(format!(
            "conv_transpose_2d currently requires f16/f32 weights, got {}",
            src0.desc.ty.name()
        ));
    }
    if src1.ne[3] != 1 || tensor.ne[3] != 1 {
        return Err("conv_transpose_2d currently requires batch size 1".to_string());
    }

    let kw = i32_dim(src0, 0)?;
    let kh = i32_dim(src0, 1)?;
    let args = KArgsConvTranspose2d {
        ic: i32_dim(src1, 2)?,
        ih: i32_dim(src1, 1)?,
        iw: i32_dim(src1, 0)?,
        kh,
        kw,
        oc: i32_dim(tensor, 2)?,
        s0: tensor.op_param_i32(0),
        nb0: u64::try_from(tensor.nb[0])
            .map_err(|_| "conv_transpose_2d nb0 exceeds u64".to_string())?,
        nb1: u64::try_from(tensor.nb[1])
            .map_err(|_| "conv_transpose_2d nb1 exceeds u64".to_string())?,
        nb2: u64::try_from(tensor.nb[2])
            .map_err(|_| "conv_transpose_2d nb2 exceeds u64".to_string())?,
    };

    let smem = ggml_pad(
        usize::try_from(
            i64::from(kw)
                .checked_mul(i64::from(kh))
                .and_then(|value| value.checked_mul(std::mem::size_of::<f32>() as i64))
                .ok_or_else(|| "conv_transpose_2d shared memory size overflow".to_string())?,
        )
        .map_err(|_| "conv_transpose_2d shared memory size exceeds usize".to_string())?,
        16,
    );

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, src1_id),
            buffer_ref(compiled, 3, tensor.id),
        ],
        &[(0, smem)],
        MetalSize {
            width: tensor.ne[0].max(1) as u64,
            height: tensor.ne[1].max(1) as u64,
            depth: tensor.ne[2].max(1) as u64,
        },
        MetalSize {
            width: kw.max(1) as u64,
            height: kh.max(1) as u64,
            depth: 1,
        },
    )
}

fn dispatch_upscale(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("upscale src0 {} is invalid", src0_id))?;
    if src0.desc.ty != TensorType::F32 || tensor.desc.ty != TensorType::F32 {
        return Err("upscale currently requires f32 input/output".to_string());
    }

    let mut sf0 = tensor.ne[0] as f32 / src0.ne[0] as f32;
    let mut sf1 = tensor.ne[1] as f32 / src0.ne[1] as f32;
    let sf2 = tensor.ne[2] as f32 / src0.ne[2] as f32;
    let sf3 = tensor.ne[3] as f32 / src0.ne[3] as f32;

    let mode_flags = tensor.op_param_i32(0);
    let mut poffs = 0.5f32;
    if (mode_flags & GGML_SCALE_FLAG_ALIGN_CORNERS) != 0 {
        poffs = 0.0;
        sf0 = if tensor.ne[0] > 1 && src0.ne[0] > 1 {
            (tensor.ne[0] - 1) as f32 / (src0.ne[0] - 1) as f32
        } else {
            sf0
        };
        sf1 = if tensor.ne[1] > 1 && src0.ne[1] > 1 {
            (tensor.ne[1] - 1) as f32 / (src0.ne[1] - 1) as f32
        } else {
            sf1
        };
    }

    let args = KArgsUpscale {
        ne00: src0.ne[0],
        ne01: src0.ne[1],
        ne02: src0.ne[2],
        ne03: src0.ne[3],
        nb00: u64::try_from(src0.nb[0]).map_err(|_| "upscale nb00 exceeds u64".to_string())?,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "upscale nb01 exceeds u64".to_string())?,
        nb02: u64::try_from(src0.nb[2]).map_err(|_| "upscale nb02 exceeds u64".to_string())?,
        nb03: u64::try_from(src0.nb[3]).map_err(|_| "upscale nb03 exceeds u64".to_string())?,
        ne0: tensor.ne[0],
        ne1: tensor.ne[1],
        ne2: tensor.ne[2],
        ne3: tensor.ne[3],
        nb0: u64::try_from(tensor.nb[0]).map_err(|_| "upscale nb0 exceeds u64".to_string())?,
        nb1: u64::try_from(tensor.nb[1]).map_err(|_| "upscale nb1 exceeds u64".to_string())?,
        nb2: u64::try_from(tensor.nb[2]).map_err(|_| "upscale nb2 exceeds u64".to_string())?,
        nb3: u64::try_from(tensor.nb[3]).map_err(|_| "upscale nb3 exceeds u64".to_string())?,
        sf0,
        sf1,
        sf2,
        sf3,
        poffs,
    };

    let nth = stage
        .pipeline
        .max_threads_per_threadgroup
        .min(tensor.ne[0].max(1) as u64)
        .max(1);

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, tensor.id),
        ],
        &[],
        MetalSize {
            width: tensor.ne[1].max(1) as u64,
            height: tensor.ne[2].max(1) as u64,
            depth: tensor.ne[3].max(1) as u64,
        },
        MetalSize {
            width: nth,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_timestep_embedding(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("timestep_embedding src0 {} is invalid", src0_id))?;
    if src0.desc.ty != TensorType::F32 || tensor.desc.ty != TensorType::F32 {
        return Err("timestep_embedding currently requires f32 input/output".to_string());
    }

    let dim = tensor.op_param_i32(0);
    let max_period = tensor.op_param_i32(1);
    let args = KArgsTimestepEmbedding {
        nb1: u64::try_from(tensor.nb[1])
            .map_err(|_| "timestep_embedding nb1 exceeds u64".to_string())?,
        dim,
        max_period,
    };
    let nth = stage
        .pipeline
        .max_threads_per_threadgroup
        .min(std::cmp::max(1, dim / 2) as u64)
        .max(1);

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, tensor.id),
        ],
        &[],
        MetalSize {
            width: src0.ne[0].max(1) as u64,
            height: 1,
            depth: 1,
        },
        MetalSize {
            width: nth,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_mul_mat(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("mul_mat src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("mul_mat src1 {} is invalid", src1_id))?;
    let base = stage.descriptor.base_name.as_str();
    let ne02 = i32_dim(src0, 2)?;
    let ne03 = i32_dim(src0, 3)?;
    let ne12 = i32_dim(src1, 2)?;
    let ne13 = i32_dim(src1, 3)?;
    if ne02 == 0 || ne03 == 0 {
        return Err("mul_mat source batch dimensions must be non-zero".to_string());
    }
    if ne12 % ne02 != 0 {
        return Err(format!(
            "mul_mat source batch ratio ne12/ne02 is not integral: src0={} {:?} src1={} {:?} ne12={} ne02={}",
            src0.name().unwrap_or("<unnamed>"),
            src0.ne,
            src1.name().unwrap_or("<unnamed>"),
            src1.ne,
            ne12,
            ne02
        ));
    }
    if ne13 % ne03 != 0 {
        return Err(format!(
            "mul_mat source batch ratio ne13/ne03 is not integral: src0={} {:?} src1={} {:?} ne13={} ne03={}",
            src0.name().unwrap_or("<unnamed>"),
            src0.ne,
            src1.name().unwrap_or("<unnamed>"),
            src1.ne,
            ne13,
            ne03
        ));
    }
    let r2 = i16::try_from(ne12 / ne02)
        .map_err(|_| format!("mul_mat r2 {} exceeds i16", ne12 / ne02))?;
    let r3 = i16::try_from(ne13 / ne03)
        .map_err(|_| format!("mul_mat r3 {} exceeds i16", ne13 / ne03))?;

    if base.starts_with("kernel_mul_mm_") {
        let ne00 = i32_dim(src0, 0)?;
        let ne01 = i32_dim(src0, 1)?;
        let ne0 = i32_dim(tensor, 0)?;
        let ne1 = i32_dim(tensor, 1)?;
        let args = KArgsMulMm {
            ne00,
            ne02,
            nb01: u64::try_from(src0.nb[1]).map_err(|_| "mul_mm nb01 exceeds u64".to_string())?,
            nb02: u64::try_from(src0.nb[2]).map_err(|_| "mul_mm nb02 exceeds u64".to_string())?,
            nb03: u64::try_from(src0.nb[3]).map_err(|_| "mul_mm nb03 exceeds u64".to_string())?,
            ne12,
            nb10: u64::try_from(src1.nb[0]).map_err(|_| "mul_mm nb10 exceeds u64".to_string())?,
            nb11: u64::try_from(src1.nb[1]).map_err(|_| "mul_mm nb11 exceeds u64".to_string())?,
            nb12: u64::try_from(src1.nb[2]).map_err(|_| "mul_mm nb12 exceeds u64".to_string())?,
            nb13: u64::try_from(src1.nb[3]).map_err(|_| "mul_mm nb13 exceeds u64".to_string())?,
            ne0,
            ne1,
            r2,
            r3,
        };
        return runtime.dispatch_compute(
            &stage.pipeline,
            bytes_of(&args),
            &[
                buffer_ref(compiled, 1, src0_id),
                buffer_ref(compiled, 2, src1_id),
                buffer_ref(compiled, 3, tensor.id),
            ],
            &[(0, stage.pipeline.smem_bytes)],
            MetalSize {
                width: ((ne1 + 31) / 32) as u64,
                height: ((ne01 + 63) / 64) as u64,
                depth: (ne12 * ne13) as u64,
            },
            MetalSize {
                width: 128,
                height: 1,
                depth: 1,
            },
        );
    }

    if base.starts_with("kernel_mul_mv_ext_") {
        let ne00 = i32_dim(src0, 0)?;
        let ne01 = i32_dim(src0, 1)?;
        let ne10 = i32_dim(src1, 0)?;
        let ne11 = i32_dim(src1, 1)?;
        let ne0 = i32_dim(tensor, 0)?;
        let ne1 = i32_dim(tensor, 1)?;
        let nsg = constant_i16(&stage.descriptor.constants, 600)? as i32;
        let nxpsg = stage
            .descriptor
            .constants
            .iter()
            .find(|constant| constant.idx == 601)
            .and_then(|constant| match constant.value {
                FunctionConstantValue::Int16(value) => Some(i32::from(value)),
                _ => None,
            })
            .unwrap_or_else(|| {
                if ne00 % 256 == 0 && ne11 < 3 {
                    16
                } else if ne00 % 128 == 0 {
                    8
                } else {
                    4
                }
            });
        let r1ptg = parse_trailing_i32(base, "_r1_")?;
        let nypsg = 32 / nxpsg;
        let r0ptg = nypsg * nsg;
        let args = KArgsMulMvExt {
            ne00,
            ne01,
            ne02,
            nb00: u64::try_from(src0.nb[0])
                .map_err(|_| "mul_mv_ext nb00 exceeds u64".to_string())?,
            nb01: u64::try_from(src0.nb[1])
                .map_err(|_| "mul_mv_ext nb01 exceeds u64".to_string())?,
            nb02: u64::try_from(src0.nb[2])
                .map_err(|_| "mul_mv_ext nb02 exceeds u64".to_string())?,
            nb03: u64::try_from(src0.nb[3])
                .map_err(|_| "mul_mv_ext nb03 exceeds u64".to_string())?,
            ne10,
            ne11,
            ne12,
            nb10: u64::try_from(src1.nb[0])
                .map_err(|_| "mul_mv_ext nb10 exceeds u64".to_string())?,
            nb11: u64::try_from(src1.nb[1])
                .map_err(|_| "mul_mv_ext nb11 exceeds u64".to_string())?,
            nb12: u64::try_from(src1.nb[2])
                .map_err(|_| "mul_mv_ext nb12 exceeds u64".to_string())?,
            nb13: u64::try_from(src1.nb[3])
                .map_err(|_| "mul_mv_ext nb13 exceeds u64".to_string())?,
            ne0,
            ne1,
            r2,
            r3,
        };
        return runtime.dispatch_compute(
            &stage.pipeline,
            bytes_of(&args),
            &[
                buffer_ref(compiled, 1, src0_id),
                buffer_ref(compiled, 2, src1_id),
                buffer_ref(compiled, 3, tensor.id),
            ],
            &[],
            MetalSize {
                width: ((ne01 + r0ptg - 1) / r0ptg) as u64,
                height: ((ne11 + r1ptg - 1) / r1ptg) as u64,
                depth: (ne12 * ne13) as u64,
            },
            MetalSize {
                width: 32,
                height: nsg as u64,
                depth: 1,
            },
        );
    }

    if base.starts_with("kernel_mul_mv_") {
        let ne00 = i32_dim(src0, 0)?;
        let ne01 = i32_dim(src0, 1)?;
        let ne10 = i32_dim(src1, 0)?;
        let ne11 = i32_dim(src1, 1)?;
        let ne0 = i32_dim(tensor, 0)?;
        let ne1 = i32_dim(tensor, 1)?;
        let args = KArgsMulMv {
            ne00,
            ne01,
            ne02,
            nb00: u64::try_from(src0.nb[0]).map_err(|_| "mul_mv nb00 exceeds u64".to_string())?,
            nb01: u64::try_from(src0.nb[1]).map_err(|_| "mul_mv nb01 exceeds u64".to_string())?,
            nb02: u64::try_from(src0.nb[2]).map_err(|_| "mul_mv nb02 exceeds u64".to_string())?,
            nb03: u64::try_from(src0.nb[3]).map_err(|_| "mul_mv nb03 exceeds u64".to_string())?,
            ne10,
            ne11,
            ne12,
            nb10: u64::try_from(src1.nb[0]).map_err(|_| "mul_mv nb10 exceeds u64".to_string())?,
            nb11: u64::try_from(src1.nb[1]).map_err(|_| "mul_mv nb11 exceeds u64".to_string())?,
            nb12: u64::try_from(src1.nb[2]).map_err(|_| "mul_mv nb12 exceeds u64".to_string())?,
            nb13: u64::try_from(src1.nb[3]).map_err(|_| "mul_mv nb13 exceeds u64".to_string())?,
            ne0,
            ne1,
            nr0: stage.pipeline.nr0,
            r2,
            r3,
        };

        let scalar_like = matches!(
            src0.desc.ty,
            TensorType::F32 | TensorType::F16 | TensorType::BF16 | TensorType::Q8_0
        );
        let tg_x = if scalar_like {
            (ne01 + stage.pipeline.nr0 - 1) / stage.pipeline.nr0
        } else {
            (ne01 + stage.pipeline.nr0 * stage.pipeline.nsg - 1)
                / (stage.pipeline.nr0 * stage.pipeline.nsg)
        };
        let tg_y = (ne11 + stage.pipeline.nr1 - 1) / stage.pipeline.nr1;
        let smem = if stage.pipeline.smem_bytes > 0 {
            vec![(0, stage.pipeline.smem_bytes)]
        } else {
            Vec::new()
        };

        return runtime.dispatch_compute(
            &stage.pipeline,
            bytes_of(&args),
            &[
                buffer_ref(compiled, 1, src0_id),
                buffer_ref(compiled, 2, src1_id),
                buffer_ref(compiled, 3, tensor.id),
            ],
            &smem,
            MetalSize {
                width: tg_x as u64,
                height: tg_y as u64,
                depth: (ne12 * ne13) as u64,
            },
            MetalSize {
                width: 32,
                height: stage.pipeline.nsg as u64,
                depth: 1,
            },
        );
    }

    Err(format!(
        "unsupported mul_mat pipeline '{}'",
        stage.descriptor.base_name
    ))
}

fn dispatch_mul_mat_id(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src2_id = tensor_src(tensor, 2)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("mul_mat_id src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("mul_mat_id src1 {} is invalid", src1_id))?;
    let src2 = ctx
        .tensor(src2_id)
        .ok_or_else(|| format!("mul_mat_id src2 {} is invalid", src2_id))?;
    let stage = main_stage(node, tensor.op)?;
    let base = stage.descriptor.base_name.as_str();

    if base.starts_with("kernel_mul_mm_id_") {
        let tail_buf = resolve_tail_buffer(compiled)?;
        let map_stage = stage_kind(node, MetalStageKind::Aux, tensor.op)?;
        let tpe_bytes = mul_mat_id_extra_tpe_bytes(src0)?;
        let args_map0 = KArgsMulMmIdMap0 {
            ne02: i32_dim(src0, 2)?,
            ne10: i32_dim(src1, 0)?,
            ne11: i32_dim(src1, 1)?,
            nb11: u64::try_from(src1.nb[1])
                .map_err(|_| "mul_mm_id_map0 nb11 exceeds u64".to_string())?,
            nb12: u64::try_from(src1.nb[2])
                .map_err(|_| "mul_mm_id_map0 nb12 exceeds u64".to_string())?,
            ne21: i32_dim(src2, 1)?,
            ne20: i32_dim(src2, 0)?,
            nb21: u64::try_from(src2.nb[1])
                .map_err(|_| "mul_mm_id_map0 nb21 exceeds u64".to_string())?,
        };

        runtime.dispatch_compute(
            &map_stage.pipeline,
            bytes_of(&args_map0),
            &[
                buffer_ref(compiled, 1, src2_id),
                tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 2, 0)?,
                tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 3, tpe_bytes)?,
            ],
            &[(0, map_stage.pipeline.smem_bytes)],
            MetalSize {
                width: 1,
                height: 1,
                depth: 1,
            },
            MetalSize {
                width: src0.ne[2].max(1) as u64,
                height: 1,
                depth: 1,
            },
        )?;
        // The multiply reads the map from the tail, which node ranges do not cover.
        runtime.memory_barrier_buffers()?;

        let args = KArgsMulMmId {
            ne00: i32_dim(src0, 0)?,
            ne02: i32_dim(src0, 2)?,
            nb01: u64::try_from(src0.nb[1])
                .map_err(|_| "mul_mm_id nb01 exceeds u64".to_string())?,
            nb02: u64::try_from(src0.nb[2])
                .map_err(|_| "mul_mm_id nb02 exceeds u64".to_string())?,
            nb03: u64::try_from(src0.nb[3])
                .map_err(|_| "mul_mm_id nb03 exceeds u64".to_string())?,
            ne11: i32_dim(src1, 1)?,
            nb10: u64::try_from(src1.nb[0])
                .map_err(|_| "mul_mm_id nb10 exceeds u64".to_string())?,
            nb11: u64::try_from(src1.nb[1])
                .map_err(|_| "mul_mm_id nb11 exceeds u64".to_string())?,
            nb12: u64::try_from(src1.nb[2])
                .map_err(|_| "mul_mm_id nb12 exceeds u64".to_string())?,
            nb13: u64::try_from(src1.nb[3])
                .map_err(|_| "mul_mm_id nb13 exceeds u64".to_string())?,
            ne20: i32_dim(src2, 0)?,
            ne21: i32_dim(src2, 1)?,
            ne0: i32_dim(tensor, 0)?,
            ne1: i32_dim(tensor, 1)?,
            r2: 1,
            r3: 1,
        };

        return runtime.dispatch_compute(
            &stage.pipeline,
            bytes_of(&args),
            &[
                buffer_ref(compiled, 1, src0_id),
                buffer_ref(compiled, 2, src1_id),
                tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 3, 0)?,
                tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 4, tpe_bytes)?,
                buffer_ref(compiled, 5, tensor.id),
            ],
            &[(0, stage.pipeline.smem_bytes)],
            MetalSize {
                width: ((src2.ne[1] + 31) / 32) as u64,
                height: ((src0.ne[1] + 63) / 64) as u64,
                depth: src0.ne[2].max(1) as u64,
            },
            MetalSize {
                width: 128,
                height: 1,
                depth: 1,
            },
        );
    }

    if base.starts_with("kernel_mul_mv_id_") {
        let args = KArgsMulMvId {
            nei0: i32_dim(src2, 0)?,
            nei1: i32_dim(src2, 1)?,
            nbi1: u64::try_from(src2.nb[1])
                .map_err(|_| "mul_mv_id nbi1 exceeds u64".to_string())?,
            ne00: i32_dim(src0, 0)?,
            ne01: i32_dim(src0, 1)?,
            ne02: i32_dim(src0, 2)?,
            nb00: u64::try_from(src0.nb[0])
                .map_err(|_| "mul_mv_id nb00 exceeds u64".to_string())?,
            nb01: u64::try_from(src0.nb[1])
                .map_err(|_| "mul_mv_id nb01 exceeds u64".to_string())?,
            nb02: u64::try_from(src0.nb[2])
                .map_err(|_| "mul_mv_id nb02 exceeds u64".to_string())?,
            ne10: i32_dim(src1, 0)?,
            ne11: i32_dim(src1, 1)?,
            ne12: i32_dim(src1, 2)?,
            ne13: i32_dim(src1, 3)?,
            nb10: u64::try_from(src1.nb[0])
                .map_err(|_| "mul_mv_id nb10 exceeds u64".to_string())?,
            nb11: u64::try_from(src1.nb[1])
                .map_err(|_| "mul_mv_id nb11 exceeds u64".to_string())?,
            nb12: u64::try_from(src1.nb[2])
                .map_err(|_| "mul_mv_id nb12 exceeds u64".to_string())?,
            ne0: i32_dim(tensor, 0)?,
            ne1: i32_dim(tensor, 1)?,
            nb1: u64::try_from(tensor.nb[1])
                .map_err(|_| "mul_mv_id nb1 exceeds u64".to_string())?,
            nr0: stage.pipeline.nr0,
        };

        let scalar_like = matches!(
            src0.desc.ty,
            TensorType::F32 | TensorType::F16 | TensorType::BF16 | TensorType::Q8_0
        );
        let tg_x = if scalar_like {
            (src0.ne[1] + stage.pipeline.nr0 as i64 - 1) / stage.pipeline.nr0 as i64
        } else {
            (src0.ne[1] + (stage.pipeline.nr0 * stage.pipeline.nsg) as i64 - 1)
                / (stage.pipeline.nr0 * stage.pipeline.nsg) as i64
        };
        let smem = if stage.pipeline.smem_bytes > 0 {
            vec![(0, stage.pipeline.smem_bytes)]
        } else {
            Vec::new()
        };

        return runtime.dispatch_compute(
            &stage.pipeline,
            bytes_of(&args),
            &[
                buffer_ref(compiled, 1, src0_id),
                buffer_ref(compiled, 2, src1_id),
                buffer_ref(compiled, 3, tensor.id),
                buffer_ref(compiled, 4, src2_id),
            ],
            &smem,
            MetalSize {
                width: tg_x.max(1) as u64,
                height: 1,
                depth: (src2.ne[0] * src2.ne[1]).max(1) as u64,
            },
            MetalSize {
                width: 32,
                height: stage.pipeline.nsg.max(1) as u64,
                depth: 1,
            },
        );
    }

    Err(format!(
        "unsupported mul_mat_id pipeline '{}'",
        stage.descriptor.base_name
    ))
}

fn dispatch_argsort_like(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
    top_k_mode: bool,
) -> Result<(), String> {
    let main_stage = main_stage(node, tensor.op)?;
    let merge_stage = stage_kind(node, MetalStageKind::Merge, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("argsort src0 {} is invalid", src0_id))?;

    let mut nth = 1_i32;
    while nth < src0.ne[0] as i32
        && 2 * nth
            <= i32::try_from(main_stage.pipeline.max_threads_per_threadgroup).unwrap_or(i32::MAX)
    {
        nth *= 2;
    }
    let npr = ((src0.ne[0] as i32) + nth - 1) / nth;
    let smem = ggml_pad(
        usize::try_from(nth).map_err(|_| "argsort nth overflow".to_string())?
            * std::mem::size_of::<i32>(),
        16,
    );

    let block_top_k = if top_k_mode {
        std::cmp::min(nth, i32_dim(tensor, 0)?).max(1)
    } else {
        nth.max(1)
    };
    let effective_ne0 = if top_k_mode && npr > 1 {
        (npr - 1) * block_top_k + std::cmp::min(src0.ne[0] as i32 - (npr - 1) * nth, block_top_k)
    } else if top_k_mode {
        block_top_k
    } else {
        i32_dim(tensor, 0)?
    };

    let src_nb1 = u64::try_from(src0.nb[1]).map_err(|_| "argsort nb01 exceeds u64".to_string())?;
    let src_nb2 = u64::try_from(src0.nb[2]).map_err(|_| "argsort nb02 exceeds u64".to_string())?;
    let src_nb3 = u64::try_from(src0.nb[3]).map_err(|_| "argsort nb03 exceeds u64".to_string())?;
    let _dst_nb1 =
        u64::try_from(tensor.nb[1]).map_err(|_| "argsort dst nb1 exceeds u64".to_string())?;
    let _dst_nb2 =
        u64::try_from(tensor.nb[2]).map_err(|_| "argsort dst nb2 exceeds u64".to_string())?;
    let _dst_nb3 =
        u64::try_from(tensor.nb[3]).map_err(|_| "argsort dst nb3 exceeds u64".to_string())?;
    let tmp_row_bytes = ggml_type_size_for_type(TensorType::I32)
        * usize::try_from(src0.ne[0]).map_err(|_| "argsort temp row bytes overflow".to_string())?;

    let tail_buf = resolve_tail_buffer(compiled)?;
    for i03 in 0..src0.ne[3] {
        for i02 in 0..src0.ne[2] {
            for i01 in 0..src0.ne[1] {
                let row_index = usize::try_from(i01 + src0.ne[1] * (i02 + src0.ne[2] * i03))
                    .map_err(|_| "argsort row index overflow".to_string())?;
                let src_row_offset = usize::try_from(
                    i01 * src0.nb[1] as i64 + i02 * src0.nb[2] as i64 + i03 * src0.nb[3] as i64,
                )
                .map_err(|_| "argsort src row offset overflow".to_string())?;
                let dst_row_offset = usize::try_from(
                    i01 * tensor.nb[1] as i64
                        + i02 * tensor.nb[2] as i64
                        + i03 * tensor.nb[3] as i64,
                )
                .map_err(|_| "argsort dst row offset overflow".to_string())?;
                let tmp_row_offset = row_index
                    .checked_mul(tmp_row_bytes)
                    .ok_or_else(|| "argsort temp row offset overflow".to_string())?;

                let mut dst_binding =
                    buffer_ref_with_offset(compiled, 2, tensor.id, dst_row_offset)?;
                let mut tmp_binding = tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 3, tmp_row_offset)?;
                let mut merge_passes = 0usize;
                let mut parity_len = block_top_k;
                while parity_len < effective_ne0 {
                    merge_passes += 1;
                    parity_len <<= 1;
                }
                if merge_passes % 2 == 1 {
                    std::mem::swap(&mut dst_binding, &mut tmp_binding);
                }

                let args = KArgsArgsort {
                    ne00: i64_dim(src0, 0)?,
                    ne01: 1,
                    ne02: 1,
                    ne03: 1,
                    nb00: u64::try_from(src0.nb[0])
                        .map_err(|_| "argsort nb00 exceeds u64".to_string())?,
                    nb01: src_nb1,
                    nb02: src_nb2,
                    nb03: src_nb3,
                    ne0: effective_ne0,
                    ne1: 1,
                    ne2: 1,
                    ne3: 1,
                    top_k: block_top_k,
                };

                runtime.dispatch_compute(
                    &main_stage.pipeline,
                    bytes_of(&args),
                    &[
                        buffer_ref_with_offset(compiled, 1, src0_id, src_row_offset)?,
                        MetalBufferBindingRef {
                            index: 2,
                            buffer: dst_binding.buffer,
                            offset_bytes: dst_binding.offset_bytes,
                        },
                    ],
                    &[(0, smem)],
                    MetalSize {
                        width: npr.max(1) as u64,
                        height: 1,
                        depth: 1,
                    },
                    MetalSize {
                        width: nth.max(1) as u64,
                        height: 1,
                        depth: 1,
                    },
                )?;

                let mut len = block_top_k;
                while len < effective_ne0 {
                    let nm = (effective_ne0 + 2 * len - 1) / (2 * len);
                    let merge_top_k = if top_k_mode && nm == 1 {
                        i32_dim(tensor, 0)?
                    } else {
                        effective_ne0
                    };
                    let args_merge = KArgsArgsortMerge {
                        ne00: i64_dim(src0, 0)?,
                        ne01: 1,
                        ne02: 1,
                        ne03: 1,
                        nb00: u64::try_from(src0.nb[0])
                            .map_err(|_| "argsort_merge nb00 exceeds u64".to_string())?,
                        nb01: src_nb1,
                        nb02: src_nb2,
                        nb03: src_nb3,
                        ne0: effective_ne0,
                        ne1: 1,
                        ne2: 1,
                        ne3: 1,
                        top_k: merge_top_k,
                        len,
                    };
                    let merge_nth = if top_k_mode {
                        std::cmp::min(
                            512_u64,
                            std::cmp::min(
                                len.max(1) as u64,
                                merge_stage.pipeline.max_threads_per_threadgroup.max(1),
                            ),
                        )
                    } else {
                        std::cmp::min(
                            512_u64,
                            merge_stage.pipeline.max_threads_per_threadgroup.max(1),
                        )
                    };

                    runtime.dispatch_compute(
                        &merge_stage.pipeline,
                        bytes_of(&args_merge),
                        &[
                            buffer_ref_with_offset(compiled, 1, src0_id, src_row_offset)?,
                            MetalBufferBindingRef {
                                index: 2,
                                buffer: dst_binding.buffer,
                                offset_bytes: dst_binding.offset_bytes,
                            },
                            MetalBufferBindingRef {
                                index: 3,
                                buffer: tmp_binding.buffer,
                                offset_bytes: tmp_binding.offset_bytes,
                            },
                        ],
                        &[],
                        MetalSize {
                            width: nm.max(1) as u64,
                            height: 1,
                            depth: 1,
                        },
                        MetalSize {
                            width: merge_nth.max(1),
                            height: 1,
                            depth: 1,
                        },
                    )?;

                    std::mem::swap(&mut dst_binding, &mut tmp_binding);
                    len <<= 1;
                }
            }
        }
    }

    Ok(())
}

fn dispatch_rope(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src2_id = tensor_src_opt(tensor, 2);
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("rope src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("rope src1 {} is invalid", src1_id))?;

    if src1.desc.ty != TensorType::I32 {
        return Err(format!(
            "rope positions tensor must be I32, got {}",
            src1.desc.ty.name()
        ));
    }

    let src0_shape = shape4(src0)?;
    let src1_shape = shape4(src1)?;
    let dst_shape = shape4(tensor)?;

    if src1_shape.ne[0] % src0_shape.ne[2] != 0 || src1_shape.ne[0] < src0_shape.ne[2] {
        return Err(format!(
            "rope positions shape is incompatible: ne10={} ne02={}",
            src1_shape.ne[0], src0_shape.ne[2]
        ));
    }

    let args = KArgsRope {
        ne00: src0_shape.ne[0],
        ne01: src0_shape.ne[1],
        ne02: src0_shape.ne[2],
        ne03: src0_shape.ne[3],
        nb00: src0_shape.nb[0],
        nb01: src0_shape.nb[1],
        nb02: src0_shape.nb[2],
        nb03: src0_shape.nb[3],
        ne0: dst_shape.ne[0],
        ne1: dst_shape.ne[1],
        ne2: dst_shape.ne[2],
        ne3: dst_shape.ne[3],
        nb0: dst_shape.nb[0],
        nb1: dst_shape.nb[1],
        nb2: dst_shape.nb[2],
        nb3: dst_shape.nb[3],
        n_past: tensor.op_param_i32(0),
        n_dims: tensor.op_param_i32(1),
        n_ctx_orig: tensor.op_param_i32(4),
        freq_base: tensor.op_param_f32(5),
        freq_scale: tensor.op_param_f32(6),
        ext_factor: tensor.op_param_f32(7),
        attn_factor: tensor.op_param_f32(8),
        beta_fast: tensor.op_param_f32(9),
        beta_slow: tensor.op_param_f32(10),
        sect_0: tensor.op_param_i32(11),
        sect_1: tensor.op_param_i32(12),
        sect_2: tensor.op_param_i32(13),
        sect_3: tensor.op_param_i32(14),
        src2: src2_id.is_some(),
    };

    let mut nth = std::cmp::min(1024_u64, src0_shape.ne[0].max(1) as u64);
    nth = std::cmp::min(nth, stage.pipeline.max_threads_per_threadgroup.max(1));

    let src2_binding = match src2_id {
        Some(src2_id) => buffer_ref(compiled, 3, src2_id),
        None => buffer_ref(compiled, 3, src0_id),
    };

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, src1_id),
            src2_binding,
            buffer_ref(compiled, 4, tensor.id),
        ],
        &[],
        MetalSize {
            width: src0_shape.ne[1] as u64,
            height: src0_shape.ne[2] as u64,
            depth: src0_shape.ne[3] as u64,
        },
        MetalSize {
            width: nth,
            height: 1,
            depth: 1,
        },
    )
}

fn dispatch_ssm_conv(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("ssm_conv src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("ssm_conv src1 {} is invalid", src1_id))?;
    let args = KArgsSsmConv {
        ne00: i64_dim(src0, 0)?,
        ne01: i64_dim(src0, 1)?,
        ne02: i64_dim(src0, 2)?,
        nb00: u64::try_from(src0.nb[0]).map_err(|_| "ssm_conv nb00 exceeds u64".to_string())?,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "ssm_conv nb01 exceeds u64".to_string())?,
        nb02: u64::try_from(src0.nb[2]).map_err(|_| "ssm_conv nb02 exceeds u64".to_string())?,
        ne10: i64_dim(src1, 0)?,
        ne11: i64_dim(src1, 1)?,
        nb10: u64::try_from(src1.nb[0]).map_err(|_| "ssm_conv nb10 exceeds u64".to_string())?,
        nb11: u64::try_from(src1.nb[1]).map_err(|_| "ssm_conv nb11 exceeds u64".to_string())?,
        ne0: i64_dim(tensor, 0)?,
        ne1: i64_dim(tensor, 1)?,
        ne2: i64_dim(tensor, 2)?,
        nb0: u64::try_from(tensor.nb[0]).map_err(|_| "ssm_conv nb0 exceeds u64".to_string())?,
        nb1: u64::try_from(tensor.nb[1]).map_err(|_| "ssm_conv nb1 exceeds u64".to_string())?,
        nb2: u64::try_from(tensor.nb[2]).map_err(|_| "ssm_conv nb2 exceeds u64".to_string())?,
    };

    let use_batched = tensor.ne[1] > 1;
    let threadgroups = if use_batched {
        let batch_size = u64::try_from(constant_i16(&stage.descriptor.constants, FC_SSM_CONV + 0)?)
            .map_err(|_| "ssm_conv batch size exceeds u64".to_string())?;
        let n_token_batches = (tensor.ne[1].max(1) as u64).div_ceil(batch_size.max(1));
        MetalSize {
            width: src0.ne[1].max(1) as u64,
            height: n_token_batches,
            depth: src0.ne[2].max(1) as u64,
        }
    } else {
        MetalSize {
            width: src0.ne[1].max(1) as u64,
            height: tensor.ne[1].max(1) as u64,
            depth: src0.ne[2].max(1) as u64,
        }
    };
    let threads = if use_batched {
        MetalSize {
            width: u64::try_from(constant_i16(&stage.descriptor.constants, FC_SSM_CONV + 0)?)
                .map_err(|_| "ssm_conv batch size exceeds u64".to_string())?,
            height: 1,
            depth: 1,
        }
    } else {
        MetalSize {
            width: 1,
            height: 1,
            depth: 1,
        }
    };

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, src1_id),
            buffer_ref(compiled, 3, tensor.id),
        ],
        &[],
        threadgroups,
        threads,
    )
}

fn dispatch_gated_delta_net(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src2_id = tensor_src(tensor, 2)?;
    let src3_id = tensor_src(tensor, 3)?;
    let src4_id = tensor_src(tensor, 4)?;
    let src5_id = tensor_src(tensor, 5)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("gated_delta_net src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("gated_delta_net src1 {} is invalid", src1_id))?;
    let src2 = ctx
        .tensor(src2_id)
        .ok_or_else(|| format!("gated_delta_net src2 {} is invalid", src2_id))?;
    let args = KArgsGatedDeltaNet {
        ne00: i32_dim(src0, 0)?,
        ne01: i32_dim(src0, 1)?,
        ne02: i32_dim(src0, 2)?,
        ne03: i32_dim(src0, 3)?,
        nb00: u64::try_from(src0.nb[0]).map_err(|_| "gated_delta nb00 exceeds u64".to_string())?,
        nb01: u64::try_from(src0.nb[1]).map_err(|_| "gated_delta nb01 exceeds u64".to_string())?,
        nb02: u64::try_from(src0.nb[2]).map_err(|_| "gated_delta nb02 exceeds u64".to_string())?,
        nb03: u64::try_from(src0.nb[3]).map_err(|_| "gated_delta nb03 exceeds u64".to_string())?,
        ne10: i32_dim(src1, 0)?,
        ne11: i32_dim(src1, 1)?,
        ne12: i32_dim(src1, 2)?,
        ne13: i32_dim(src1, 3)?,
        nb10: u64::try_from(src1.nb[0]).map_err(|_| "gated_delta nb10 exceeds u64".to_string())?,
        nb11: u64::try_from(src1.nb[1]).map_err(|_| "gated_delta nb11 exceeds u64".to_string())?,
        nb12: u64::try_from(src1.nb[2]).map_err(|_| "gated_delta nb12 exceeds u64".to_string())?,
        nb13: u64::try_from(src1.nb[3]).map_err(|_| "gated_delta nb13 exceeds u64".to_string())?,
        ne20: i32_dim(src2, 0)?,
        ne21: i32_dim(src2, 1)?,
        ne22: i32_dim(src2, 2)?,
        ne23: i32_dim(src2, 3)?,
        nb20: u64::try_from(src2.nb[0]).map_err(|_| "gated_delta nb20 exceeds u64".to_string())?,
        nb21: u64::try_from(src2.nb[1]).map_err(|_| "gated_delta nb21 exceeds u64".to_string())?,
        nb22: u64::try_from(src2.nb[2]).map_err(|_| "gated_delta nb22 exceeds u64".to_string())?,
        nb23: u64::try_from(src2.nb[3]).map_err(|_| "gated_delta nb23 exceeds u64".to_string())?,
        ns02: i32::try_from(src0.nb[2] / std::mem::size_of::<f32>())
            .map_err(|_| "gated_delta ns02 exceeds i32".to_string())?,
        ns12: i32::try_from(src1.nb[2] / std::mem::size_of::<f32>())
            .map_err(|_| "gated_delta ns12 exceeds i32".to_string())?,
        ns22: i32::try_from(src2.nb[2] / std::mem::size_of::<f32>())
            .map_err(|_| "gated_delta ns22 exceeds i32".to_string())?,
        ne0: i32_dim(tensor, 0)?,
        ne1: i32_dim(tensor, 1)?,
        ne2: i32_dim(tensor, 2)?,
        ne3: i32_dim(tensor, 3)?,
        nb0: u64::try_from(tensor.nb[0]).map_err(|_| "gated_delta nb0 exceeds u64".to_string())?,
        nb1: u64::try_from(tensor.nb[1]).map_err(|_| "gated_delta nb1 exceeds u64".to_string())?,
        nb2: u64::try_from(tensor.nb[2]).map_err(|_| "gated_delta nb2 exceeds u64".to_string())?,
        nb3: u64::try_from(tensor.nb[3]).map_err(|_| "gated_delta nb3 exceeds u64".to_string())?,
    };

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src0_id),
            buffer_ref(compiled, 2, src1_id),
            buffer_ref(compiled, 3, src2_id),
            buffer_ref(compiled, 4, src3_id),
            buffer_ref(compiled, 5, src4_id),
            buffer_ref(compiled, 6, src5_id),
            buffer_ref(compiled, 7, tensor.id),
        ],
        &[],
        MetalSize {
            width: (src2.ne[0].max(1) as u64) / (stage.pipeline.nsg.max(1) as u64),
            height: src2.ne[1].max(1) as u64,
            depth: src2.ne[3].max(1) as u64,
        },
        MetalSize {
            width: 32,
            height: stage.pipeline.nsg.max(1) as u64,
            depth: 1,
        },
    )
}

fn dispatch_flash_attn_ext(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let q_id = tensor_src(tensor, 0)?;
    let k_id = tensor_src(tensor, 1)?;
    let v_id = tensor_src(tensor, 2)?;
    let mask_id = tensor_src_opt(tensor, 3);
    let sinks_id = tensor_src_opt(tensor, 4);

    let q = ctx
        .tensor(q_id)
        .ok_or_else(|| format!("flash_attn_ext q {} is invalid", q_id))?;
    let k = ctx
        .tensor(k_id)
        .ok_or_else(|| format!("flash_attn_ext k {} is invalid", k_id))?;
    let v = ctx
        .tensor(v_id)
        .ok_or_else(|| format!("flash_attn_ext v {} is invalid", v_id))?;
    let mask = mask_id
        .map(|id| {
            ctx.tensor(id)
                .ok_or_else(|| format!("flash_attn_ext mask {} is invalid", id))
        })
        .transpose()?;
    let sinks = sinks_id
        .map(|id| {
            ctx.tensor(id)
                .ok_or_else(|| format!("flash_attn_ext sinks {} is invalid", id))
        })
        .transpose()?;

    if q.desc.ty != TensorType::F32 {
        return Err(format!(
            "flash_attn_ext currently requires q to be F32, got {}",
            q.desc.ty.name()
        ));
    }
    if !flash_attn_supported_head_dim(
        usize::try_from(q.ne[0]).map_err(|_| "flash_attn head dim overflow".to_string())?,
    ) {
        return Err(format!("unsupported flash_attn_ext head dim {}", q.ne[0]));
    }
    if k.desc.ty != v.desc.ty {
        return Err(format!(
            "flash_attn_ext requires k/v to share a type, got {} and {}",
            k.desc.ty.name(),
            v.desc.ty.name()
        ));
    }

    let q_shape = shape4(q)?;
    let k_shape = shape4(k)?;
    let v_shape = shape4(v)?;
    let dst_shape = shape4(tensor)?;
    let has_mask = mask.is_some();
    let _has_sinks = sinks.is_some();
    let max_bias = tensor.op_param_f32(1);
    let logit_softcap = tensor.op_param_f32(2);
    let has_bias = max_bias != 0.0;
    let has_scap = logit_softcap != 0.0;

    let tail_buf = resolve_tail_buffer(compiled)?;
    let pad_bytes = flash_attn_ext_extra_pad_bytes(q, k, v, mask)?;
    let blk_bytes = flash_attn_ext_extra_blk_bytes(q, mask)?;
    let tmp_bytes = flash_attn_ext_extra_tmp_bytes(q, v)?;
    let use_vec = flash_attn_ext_use_vec(q);

    let n_head =
        usize::try_from(q_shape.ne[2]).map_err(|_| "flash_attn n_head overflow".to_string())?;
    let n_head_log2 = if n_head <= 1 {
        1_i32
    } else {
        let p = (usize::BITS - 1) - n_head.leading_zeros();
        (1usize << p) as i32
    };
    let m0 = (2.0f32).powf(-(max_bias) / (n_head_log2 as f32));
    let m1 = (2.0f32).powf(-(max_bias / 2.0) / (n_head_log2 as f32));
    let scale = if has_scap {
        tensor.op_param_f32(0) / logit_softcap
    } else {
        tensor.op_param_f32(0)
    };

    let default_mask = default_flash_mask_shape(&q_shape, &k_shape)?;
    let mask_shape = match mask {
        Some(mask) => shape4(mask)?,
        None => default_mask,
    };
    let ns10 = i32::try_from(k_shape.nb[1] / k_shape.nb[0])
        .map_err(|_| "flash_attn ns10 overflow".to_string())?;
    let ns20 = i32::try_from(v_shape.nb[1] / v_shape.nb[0])
        .map_err(|_| "flash_attn ns20 overflow".to_string())?;

    let stage_pad = node
        .stages
        .iter()
        .find(|stage| stage.descriptor.base_name == "kernel_flash_attn_ext_pad");

    if use_vec {
        let stage_main = main_stage(node, tensor.op)?;
        let stage_reduce = node
            .stages
            .iter()
            .find(|stage| stage.descriptor.base_name == "kernel_flash_attn_ext_vec_reduce")
            .ok_or_else(|| "flash_attn_ext is missing vec reduce stage".to_string())?;
        let has_kvpad = k_shape.ne[1] % OP_FLASH_ATTN_EXT_VEC_NCPSG != 0;
        let nsg = flash_attn_ext_vec_nsg(k);
        let nwg = 32_i32;

        if has_kvpad {
            let stage_pad =
                stage_pad.ok_or_else(|| "flash_attn_ext is missing vec pad stage".to_string())?;
            let pad_ncpsg =
                constant_i32(&stage_pad.descriptor.constants, FC_FLASH_ATTN_EXT_PAD + 25)?;
            let args = KArgsFlashAttnExtPad {
                ne11: k_shape.ne[1],
                ne_12_2: k_shape.ne[2],
                ne_12_3: k_shape.ne[3],
                nb11: k_shape.nb[1],
                nb12: k_shape.nb[2],
                nb13: k_shape.nb[3],
                nb21: v_shape.nb[1],
                nb22: v_shape.nb[2],
                nb23: v_shape.nb[3],
                ne31: mask_shape.ne[1],
                ne32: mask_shape.ne[2],
                ne33: mask_shape.ne[3],
                nb31: mask_shape.nb[1],
                nb32: mask_shape.nb[2],
                nb33: mask_shape.nb[3],
            };

            runtime.dispatch_compute(
                &stage_pad.pipeline,
                bytes_of(&args),
                &[
                    buffer_ref(compiled, 1, k_id),
                    buffer_ref(compiled, 2, v_id),
                    mask_id
                        .map(|id| buffer_ref(compiled, 3, id))
                        .unwrap_or_else(|| buffer_ref(compiled, 3, q_id)),
                    tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 4, 0)?,
                ],
                &[],
                MetalSize {
                    width: pad_ncpsg as u64,
                    height: k_shape.ne[2].max(mask_shape.ne[2]) as u64,
                    depth: k_shape.ne[3].max(mask_shape.ne[3]) as u64,
                },
                MetalSize {
                    width: 32,
                    height: 1,
                    depth: 1,
                },
            )?;
            runtime.memory_barrier_buffers()?;
        }

        let args = KArgsFlashAttnExtVec {
            ne01: q_shape.ne[1],
            ne02: q_shape.ne[2],
            ne03: q_shape.ne[3],
            nb01: q_shape.nb[1],
            nb02: q_shape.nb[2],
            nb03: q_shape.nb[3],
            ne11: k_shape.ne[1],
            ne_12_2: k_shape.ne[2],
            ne_12_3: k_shape.ne[3],
            ns10,
            nb11: k_shape.nb[1],
            nb12: k_shape.nb[2],
            nb13: k_shape.nb[3],
            ns20,
            nb21: v_shape.nb[1],
            nb22: v_shape.nb[2],
            nb23: v_shape.nb[3],
            ne31: mask_shape.ne[1],
            ne32: mask_shape.ne[2],
            ne33: mask_shape.ne[3],
            nb31: mask_shape.nb[1],
            nb32: mask_shape.nb[2],
            nb33: mask_shape.nb[3],
            ne1: dst_shape.ne[1],
            ne2: dst_shape.ne[2],
            ne3: dst_shape.ne[3],
            scale,
            max_bias,
            m0,
            m1,
            n_head_log2,
            logit_softcap,
        };

        runtime.dispatch_compute(
            &stage_main.pipeline,
            bytes_of(&args),
            &[
                buffer_ref(compiled, 1, q_id),
                buffer_ref(compiled, 2, k_id),
                buffer_ref(compiled, 3, v_id),
                mask_id
                    .map(|id| buffer_ref(compiled, 4, id))
                    .unwrap_or_else(|| buffer_ref(compiled, 4, q_id)),
                sinks_id
                    .map(|id| buffer_ref(compiled, 5, id))
                    .unwrap_or_else(|| buffer_ref(compiled, 5, q_id)),
                tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 6, 0)?,
                tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 7, pad_bytes + blk_bytes)?,
            ],
            &[(0, stage_main.pipeline.smem_bytes)],
            MetalSize {
                width: ((q_shape.ne[1] + OP_FLASH_ATTN_EXT_VEC_NQPSG - 1)
                    / OP_FLASH_ATTN_EXT_VEC_NQPSG) as u64,
                height: q_shape.ne[2] as u64,
                depth: (q_shape.ne[3] * nwg) as u64,
            },
            MetalSize {
                width: 32,
                height: nsg as u64,
                depth: 1,
            },
        )?;
        runtime.memory_barrier_buffers()?;

        let args_reduce = KArgsFlashAttnExtVecReduce {
            nrows: i32::try_from(
                usize::try_from(dst_shape.ne[1])
                    .map_err(|_| "flash_attn reduce ne1 overflow".to_string())?
                    .checked_mul(
                        usize::try_from(dst_shape.ne[2])
                            .map_err(|_| "flash_attn reduce ne2 overflow".to_string())?,
                    )
                    .and_then(|v| v.checked_mul(usize::try_from(dst_shape.ne[3]).ok()?))
                    .ok_or_else(|| "flash_attn reduce nrows overflow".to_string())?,
            )
            .map_err(|_| "flash_attn reduce nrows exceeds i32".to_string())?,
        };

        let _ = tmp_bytes;

        return runtime.dispatch_compute(
            &stage_reduce.pipeline,
            bytes_of(&args_reduce),
            &[
                tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 1, pad_bytes + blk_bytes)?,
                buffer_ref(compiled, 2, tensor.id),
            ],
            &[],
            MetalSize {
                width: args_reduce.nrows as u64,
                height: 1,
                depth: 1,
            },
            MetalSize {
                width: (32 * nwg) as u64,
                height: 1,
                depth: 1,
            },
        );
    }

    // Pick the attention kernel by stage KIND. Matching on the name prefix
    // also matched the aux `kernel_flash_attn_ext_pad` / `..._blk` stages,
    // which the selector pushes FIRST: the "main" dispatch then re-ran the
    // block-mask kernel with the attention kernel's arguments, so the
    // attention output was never written and the layer consumed whatever
    // stale bytes sat in its slot (prefill batches >= 20 take this path —
    // the model stayed fluent but answered from corrupted attention).
    let stage_main = main_stage(node, tensor.op)?;
    let stage_blk = node
        .stages
        .iter()
        .find(|stage| stage.descriptor.base_name == "kernel_flash_attn_ext_blk");
    let has_kvpad = k_shape.ne[1] % OP_FLASH_ATTN_EXT_NCPSG != 0;
    let nsg = if q_shape.ne[0] >= 512 { 8_i32 } else { 4_i32 };
    let bc_mask = has_mask && mask_shape.ne[1] % 8 != 0;

    if has_kvpad {
        let stage_pad =
            stage_pad.ok_or_else(|| "flash_attn_ext is missing pad stage".to_string())?;
        let pad_ncpsg = constant_i32(&stage_pad.descriptor.constants, FC_FLASH_ATTN_EXT_PAD + 25)?;
        let args = KArgsFlashAttnExtPad {
            ne11: k_shape.ne[1],
            ne_12_2: k_shape.ne[2],
            ne_12_3: k_shape.ne[3],
            nb11: k_shape.nb[1],
            nb12: k_shape.nb[2],
            nb13: k_shape.nb[3],
            nb21: v_shape.nb[1],
            nb22: v_shape.nb[2],
            nb23: v_shape.nb[3],
            ne31: mask_shape.ne[1],
            ne32: mask_shape.ne[2],
            ne33: mask_shape.ne[3],
            nb31: mask_shape.nb[1],
            nb32: mask_shape.nb[2],
            nb33: mask_shape.nb[3],
        };

        runtime.dispatch_compute(
            &stage_pad.pipeline,
            bytes_of(&args),
            &[
                buffer_ref(compiled, 1, k_id),
                buffer_ref(compiled, 2, v_id),
                mask_id
                    .map(|id| buffer_ref(compiled, 3, id))
                    .unwrap_or_else(|| buffer_ref(compiled, 3, q_id)),
                tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 4, 0)?,
            ],
            &[],
            MetalSize {
                width: pad_ncpsg as u64,
                height: k_shape.ne[2].max(mask_shape.ne[2]) as u64,
                depth: k_shape.ne[3].max(mask_shape.ne[3]) as u64,
            },
            MetalSize {
                width: 32,
                height: 1,
                depth: 1,
            },
        )?;
        runtime.memory_barrier_buffers()?;
    }

    if has_mask {
        let stage_blk =
            stage_blk.ok_or_else(|| "flash_attn_ext is missing blk stage".to_string())?;
        let args_blk = KArgsFlashAttnExtBlk {
            ne01: q_shape.ne[1],
            ne30: mask_shape.ne[0],
            ne31: mask_shape.ne[1],
            ne32: mask_shape.ne[2],
            ne33: mask_shape.ne[3],
            nb31: mask_shape.nb[1],
            nb32: mask_shape.nb[2],
            nb33: mask_shape.nb[3],
        };

        runtime.dispatch_compute(
            &stage_blk.pipeline,
            bytes_of(&args_blk),
            &[
                mask_id
                    .map(|id| buffer_ref(compiled, 1, id))
                    .unwrap_or_else(|| buffer_ref(compiled, 1, q_id)),
                tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 2, pad_bytes)?,
            ],
            &[],
            MetalSize {
                width: ((i64::from(args_blk.ne30) + i64::from(OP_FLASH_ATTN_EXT_NCPSG) - 1)
                    / i64::from(OP_FLASH_ATTN_EXT_NCPSG)) as u64,
                height: ((i64::from(args_blk.ne01) + i64::from(OP_FLASH_ATTN_EXT_NQPSG) - 1)
                    / i64::from(OP_FLASH_ATTN_EXT_NQPSG)) as u64,
                depth: i64::from(args_blk.ne32 * args_blk.ne33) as u64,
            },
            MetalSize {
                width: 32,
                height: 1,
                depth: 1,
            },
        )?;
        runtime.memory_barrier_buffers()?;
    }

    let args = KArgsFlashAttnExt {
        ne01: q_shape.ne[1],
        ne02: q_shape.ne[2],
        ne03: q_shape.ne[3],
        nb01: q_shape.nb[1],
        nb02: q_shape.nb[2],
        nb03: q_shape.nb[3],
        ne11: k_shape.ne[1],
        ne_12_2: k_shape.ne[2],
        ne_12_3: k_shape.ne[3],
        ns10,
        nb11: k_shape.nb[1],
        nb12: k_shape.nb[2],
        nb13: k_shape.nb[3],
        ns20,
        nb21: v_shape.nb[1],
        nb22: v_shape.nb[2],
        nb23: v_shape.nb[3],
        ne31: mask_shape.ne[1],
        ne32: mask_shape.ne[2],
        ne33: mask_shape.ne[3],
        nb31: mask_shape.nb[1],
        nb32: mask_shape.nb[2],
        nb33: mask_shape.nb[3],
        ne1: dst_shape.ne[1],
        ne2: dst_shape.ne[2],
        ne3: dst_shape.ne[3],
        scale,
        max_bias,
        m0,
        m1,
        n_head_log2,
        logit_softcap,
    };

    let _ = tmp_bytes;
    let _ = has_bias;
    let _ = bc_mask;

    runtime.dispatch_compute(
        &stage_main.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, q_id),
            buffer_ref(compiled, 2, k_id),
            buffer_ref(compiled, 3, v_id),
            mask_id
                .map(|id| buffer_ref(compiled, 4, id))
                .unwrap_or_else(|| buffer_ref(compiled, 4, q_id)),
            sinks_id
                .map(|id| buffer_ref(compiled, 5, id))
                .unwrap_or_else(|| buffer_ref(compiled, 5, q_id)),
            tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 6, 0)?,
            tail_node_buffer_ref(&tail_buf, compiled.tail_buffer_size, node, 7, pad_bytes)?,
            buffer_ref(compiled, 8, tensor.id),
        ],
        &[(0, stage_main.pipeline.smem_bytes)],
        MetalSize {
            width: ((q_shape.ne[1] + OP_FLASH_ATTN_EXT_NQPSG - 1) / OP_FLASH_ATTN_EXT_NQPSG) as u64,
            height: q_shape.ne[2] as u64,
            depth: q_shape.ne[3] as u64,
        },
        MetalSize {
            width: 32,
            height: nsg as u64,
            depth: 1,
        },
    )
}

fn dispatch_cpy(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let stage = main_stage(node, tensor.op)?;
    let src0_id = tensor_src(tensor, 0)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("cpy src0 {} is invalid", src0_id))?;
    dispatch_cpy_stage(
        runtime,
        compiled,
        stage,
        src0,
        src0_id,
        tensor.id,
        tensor.desc.ty,
        0,
        Layout4::from_tensor(tensor)?,
    )
}

fn dispatch_set(
    runtime: &MetalRuntime,
    ctx: &Context,
    compiled: &MetalCompiledGraph,
    tensor: &Tensor,
    node: &MetalCompiledNode,
) -> Result<(), String> {
    let src0_id = tensor_src(tensor, 0)?;
    let src1_id = tensor_src(tensor, 1)?;
    let src0 = ctx
        .tensor(src0_id)
        .ok_or_else(|| format!("set src0 {} is invalid", src0_id))?;
    let src1 = ctx
        .tensor(src1_id)
        .ok_or_else(|| format!("set src1 {} is invalid", src1_id))?;

    let pnb1 = usize::try_from(tensor.op_param_i32(0))
        .map_err(|_| format!("set pnb1 is negative: {}", tensor.op_param_i32(0)))?;
    let pnb2 = usize::try_from(tensor.op_param_i32(1))
        .map_err(|_| format!("set pnb2 is negative: {}", tensor.op_param_i32(1)))?;
    let pnb3 = usize::try_from(tensor.op_param_i32(2))
        .map_err(|_| format!("set pnb3 is negative: {}", tensor.op_param_i32(2)))?;
    let offs = usize::try_from(tensor.op_param_i32(3))
        .map_err(|_| format!("set offs is negative: {}", tensor.op_param_i32(3)))?;
    let inplace = tensor.op_param_i32(4) != 0;

    let dst_layout = Layout4 {
        ne: [
            i64_dim(src1, 0)?,
            i64_dim(src1, 1)?,
            i64_dim(src1, 2)?,
            i64_dim(src1, 3)?,
        ],
        nb: [
            ggml_type_size_for_type(tensor.desc.ty) as u64,
            u64::try_from(pnb1).map_err(|_| "set pnb1 exceeds u64".to_string())?,
            u64::try_from(pnb2).map_err(|_| "set pnb2 exceeds u64".to_string())?,
            u64::try_from(pnb3).map_err(|_| "set pnb3 exceeds u64".to_string())?,
        ],
    };

    let mut stages = node.stages.iter();
    if !inplace {
        let stage = stages
            .next()
            .ok_or_else(|| "set op is missing copy stage".to_string())?;
        dispatch_cpy_stage(
            runtime,
            compiled,
            stage,
            src0,
            src0_id,
            tensor.id,
            tensor.desc.ty,
            0,
            Layout4::from_tensor(tensor)?,
        )?;
    }

    let stage = stages
        .next()
        .ok_or_else(|| "set op is missing main stage".to_string())?;
    dispatch_cpy_stage(
        runtime,
        compiled,
        stage,
        src1,
        src1_id,
        tensor.id,
        tensor.desc.ty,
        offs,
        dst_layout,
    )
}

fn dispatch_cpy_stage(
    runtime: &MetalRuntime,
    compiled: &MetalCompiledGraph,
    stage: &MetalCompiledStage,
    src: &Tensor,
    src_id: TensorId,
    dst_id: TensorId,
    dst_ty: TensorType,
    dst_extra_offset: usize,
    dst_layout: Layout4,
) -> Result<(), String> {
    let ne00 = i64_dim(src, 0)?;
    let ne01 = i64_dim(src, 1)?;
    let ne02 = i64_dim(src, 2)?;
    let ne03 = i64_dim(src, 3)?;
    let nb00 = u64::try_from(src.nb[0]).map_err(|_| "cpy nb00 exceeds u64".to_string())?;
    let nb01 = u64::try_from(src.nb[1]).map_err(|_| "cpy nb01 exceeds u64".to_string())?;
    let nb02 = u64::try_from(src.nb[2]).map_err(|_| "cpy nb02 exceeds u64".to_string())?;
    let nb03 = u64::try_from(src.nb[3]).map_err(|_| "cpy nb03 exceeds u64".to_string())?;

    let src_blck = ggml_blck_size_for_type(src.desc.ty) as i64;
    if ne00 % src_blck != 0 {
        return Err(format!(
            "cpy source dim0 {} is not divisible by block size {} for {}",
            ne00,
            src_blck,
            src.desc.ty.name()
        ));
    }

    let mut nk0 = ne00;
    if src.desc.ty.is_quantized() {
        nk0 = ne00 / 16;
    } else if dst_ty.is_quantized() {
        nk0 = ne00 / ggml_blck_size_for_type(dst_ty) as i64;
    }

    let max_threads = stage.pipeline.max_threads_per_threadgroup.max(1);
    let mut nth = std::cmp::min(nk0.max(1) as u64, max_threads);
    let mut nrptg = 1u64;

    if ggml_blck_size_for_type(src.desc.ty) == 1 && ggml_blck_size_for_type(dst_ty) == 1 {
        if nth > nk0 as u64 {
            nrptg = nth.div_ceil(nk0.max(1) as u64);
            nth = nk0.max(1) as u64;
            if nrptg * nth > max_threads {
                nrptg = nrptg.saturating_sub(1).max(1);
            }
        }
    }

    nth = std::cmp::min(nth, nk0.max(1) as u64);

    let args = KArgsCpy {
        nk0,
        ne00,
        ne01,
        ne02,
        ne03,
        nb00,
        nb01,
        nb02,
        nb03,
        ne0: dst_layout.ne[0],
        ne1: dst_layout.ne[1],
        ne2: dst_layout.ne[2],
        ne3: dst_layout.ne[3],
        nb0: dst_layout.nb[0],
        nb1: dst_layout.nb[1],
        nb2: dst_layout.nb[2],
        nb3: dst_layout.nb[3],
    };

    let nw0 = if nrptg == 1 {
        (nk0.max(1) as u64).div_ceil(nth)
    } else {
        1
    };
    let width = nw0
        .checked_mul((ne01.max(1) as u64).div_ceil(nrptg))
        .ok_or_else(|| "overflow computing cpy threadgroup width".to_string())?;

    runtime.dispatch_compute(
        &stage.pipeline,
        bytes_of(&args),
        &[
            buffer_ref(compiled, 1, src_id),
            buffer_ref_with_offset(compiled, 2, dst_id, dst_extra_offset)?,
        ],
        &[],
        MetalSize {
            width,
            height: ne02.max(1) as u64,
            depth: ne03.max(1) as u64,
        },
        MetalSize {
            width: nth,
            height: nrptg,
            depth: 1,
        },
    )
}

#[derive(Clone, Copy, Debug, Default)]
struct Shape4 {
    ne: [i32; 4],
    nb: [u64; 4],
    numel: usize,
}

#[derive(Clone, Copy, Debug)]
struct Layout4 {
    ne: [i64; 4],
    nb: [u64; 4],
}

impl Layout4 {
    fn from_tensor(tensor: &Tensor) -> Result<Self, String> {
        Ok(Self {
            ne: [
                i64_dim(tensor, 0)?,
                i64_dim(tensor, 1)?,
                i64_dim(tensor, 2)?,
                i64_dim(tensor, 3)?,
            ],
            nb: [
                u64::try_from(tensor.nb[0]).map_err(|_| "layout nb0 exceeds u64".to_string())?,
                u64::try_from(tensor.nb[1]).map_err(|_| "layout nb1 exceeds u64".to_string())?,
                u64::try_from(tensor.nb[2]).map_err(|_| "layout nb2 exceeds u64".to_string())?,
                u64::try_from(tensor.nb[3]).map_err(|_| "layout nb3 exceeds u64".to_string())?,
            ],
        })
    }
}

fn shape4(tensor: &Tensor) -> Result<Shape4, String> {
    let mut ne = [1i32; 4];
    let mut nb = [0u64; 4];
    for i in 0..4 {
        ne[i] = i32::try_from(tensor.ne[i]).map_err(|_| {
            format!(
                "tensor '{}' ne[{}] exceeds i32",
                tensor.name().unwrap_or("<unnamed>"),
                i
            )
        })?;
        nb[i] = u64::try_from(tensor.nb[i]).map_err(|_| {
            format!(
                "tensor '{}' nb[{}] exceeds u64",
                tensor.name().unwrap_or("<unnamed>"),
                i
            )
        })?;
    }
    let numel = usize::try_from(tensor.nelements()).map_err(|_| {
        format!(
            "tensor '{}' numel exceeds usize",
            tensor.name().unwrap_or("<unnamed>")
        )
    })?;
    Ok(Shape4 { ne, nb, numel })
}

fn nrows(shape: &Shape4) -> usize {
    (shape.ne[1] as usize)
        .saturating_mul(shape.ne[2] as usize)
        .saturating_mul(shape.ne[3] as usize)
}

fn binding(
    compiled: &MetalCompiledGraph,
    tensor_id: TensorId,
) -> Result<&MetalTensorBinding, String> {
    compiled
        .bindings
        .get(&tensor_id)
        .ok_or_else(|| format!("compiled graph has no binding for tensor {}", tensor_id))
}

/// THE resolution rule for logical context offsets: below ro_split the
/// bytes live in the read-only weight buffer at the same offset, above it
/// in the main (dirty) buffer at offset - ro_split. With no ro buffer
/// (ro_split == 0) this is the identity on the main buffer.
fn resolve_buffer_offset(
    compiled: &MetalCompiledGraph,
    offset_bytes: usize,
) -> (&makepad_ai_metal::MetalBuffer, usize) {
    if offset_bytes < compiled.ro_split {
        if let Some(ro_buffer) = &compiled.ro_buffer {
            return (ro_buffer, offset_bytes);
        }
    }
    (&compiled.main_buffer, offset_bytes - compiled.ro_split)
}

/// Resolution for WRITES: the target must land in the main (dirty)
/// buffer — nothing may write the read-only weight region. Returns the
/// main-buffer-relative offset.
fn resolve_main_write_offset(
    compiled: &MetalCompiledGraph,
    offset_bytes: usize,
) -> Result<usize, String> {
    if offset_bytes < compiled.ro_split {
        return Err(format!(
            "write targets the read-only weight region (offset {} < split {})",
            offset_bytes, compiled.ro_split
        ));
    }
    Ok(offset_bytes - compiled.ro_split)
}

fn buffer_ref<'a>(
    compiled: &'a MetalCompiledGraph,
    index: u64,
    tensor_id: TensorId,
) -> MetalBufferBindingRef<'a> {
    let binding = compiled.bindings.get(&tensor_id).unwrap();
    let (buffer, offset_bytes) = resolve_buffer_offset(compiled, binding.offset_bytes);
    MetalBufferBindingRef {
        index,
        buffer,
        offset_bytes,
    }
}

fn buffer_ref_with_offset<'a>(
    compiled: &'a MetalCompiledGraph,
    index: u64,
    tensor_id: TensorId,
    extra_offset: usize,
) -> Result<MetalBufferBindingRef<'a>, String> {
    let binding = binding(compiled, tensor_id)?;
    let logical_offset = binding
        .offset_bytes
        .checked_add(extra_offset)
        .ok_or_else(|| format!("buffer binding offset overflow for tensor {}", tensor_id))?;
    let (buffer, offset_bytes) = resolve_buffer_offset(compiled, logical_offset);
    Ok(MetalBufferBindingRef {
        index,
        buffer,
        offset_bytes,
    })
}

fn resolve_tail_buffer(compiled: &MetalCompiledGraph) -> Result<MetalBuffer, String> {
    let buffer = compiled.shared_tail.as_ref().and_then(MetalSharedTail::buffer)
        .or_else(|| compiled.tail_buffer.clone())
        .ok_or_else(|| "compiled graph is missing a tail buffer".to_string())?;
    if buffer.size_bytes() < compiled.tail_buffer_size {
        return Err(format!("Metal tail buffer has {} bytes, needs {}", buffer.size_bytes(), compiled.tail_buffer_size));
    }
    Ok(buffer)
}

fn tail_node_buffer_ref<'a>(
    buffer: &'a MetalBuffer,
    tail_buffer_size: usize,
    node: &MetalCompiledNode,
    index: u64,
    local_offset: usize,
) -> Result<MetalBufferBindingRef<'a>, String> {
    let offset_bytes = node.tail_offset_bytes.checked_add(local_offset)
        .ok_or_else(|| "tail node buffer offset overflow".to_string())?;
    if offset_bytes > tail_buffer_size {
        return Err(format!("tail buffer offset {} exceeds size {}", offset_bytes, tail_buffer_size));
    }
    Ok(MetalBufferBindingRef { index, buffer, offset_bytes })
}

#[allow(dead_code)]
fn dummy_buffer_ref<'a>(index: u64, buffer: &'a makepad_ai_metal::MetalBuffer) -> MetalBufferBindingRef<'a> {
    MetalBufferBindingRef {
        index,
        buffer,
        offset_bytes: 0,
    }
}

fn stage_kind<'a>(
    node: &'a MetalCompiledNode,
    kind: MetalStageKind,
    op: Op,
) -> Result<&'a MetalCompiledStage, String> {
    node.stages
        .iter()
        .find(|stage| stage.kind == kind)
        .ok_or_else(|| format!("compiled node for op {} has no {:?} stage", op.name(), kind))
}

fn main_stage<'a>(node: &'a MetalCompiledNode, op: Op) -> Result<&'a MetalCompiledStage, String> {
    stage_kind(node, MetalStageKind::Main, op)
}

fn tensor_src(tensor: &Tensor, index: usize) -> Result<TensorId, String> {
    tensor.src[index].ok_or_else(|| {
        format!(
            "tensor '{}' is missing source {}",
            tensor.name().unwrap_or("<unnamed>"),
            index
        )
    })
}

fn tensor_src_opt(tensor: &Tensor, index: usize) -> Option<TensorId> {
    tensor.src.get(index).and_then(|src| *src)
}

fn i32_dim(tensor: &Tensor, dim: usize) -> Result<i32, String> {
    i32::try_from(tensor.ne[dim]).map_err(|_| {
        format!(
            "tensor '{}' dim {} exceeds i32",
            tensor.name().unwrap_or("<unnamed>"),
            dim
        )
    })
}

fn i64_dim(tensor: &Tensor, dim: usize) -> Result<i64, String> {
    Ok(tensor.ne[dim])
}

fn constant_i16(constants: &[makepad_ai_metal::FunctionConstant], idx: i32) -> Result<i16, String> {
    constants
        .iter()
        .find(|constant| constant.idx == idx)
        .ok_or_else(|| format!("missing function constant {}", idx))
        .and_then(|constant| match constant.value {
            FunctionConstantValue::Int16(value) => Ok(value),
            _ => Err(format!("function constant {} is not i16", idx)),
        })
}

fn constant_i32(constants: &[makepad_ai_metal::FunctionConstant], idx: i32) -> Result<i32, String> {
    constants
        .iter()
        .find(|constant| constant.idx == idx)
        .ok_or_else(|| format!("missing function constant {}", idx))
        .and_then(|constant| match constant.value {
            FunctionConstantValue::Int32(value) => Ok(value),
            _ => Err(format!("function constant {} is not i32", idx)),
        })
}

fn flash_attn_supported_head_dim(d: usize) -> bool {
    matches!(
        d,
        32 | 40 | 48 | 64 | 72 | 80 | 96 | 112 | 128 | 192 | 256 | 576
    )
}

fn flash_attn_ext_use_vec(q: &Tensor) -> bool {
    q.ne[1] < 20 && q.ne[0] % 32 == 0
}

fn flash_attn_ext_vec_nsg(k: &Tensor) -> i32 {
    let mut nsg = 1_i32;
    while 2 * 32 * nsg as i64 * i64::from(OP_FLASH_ATTN_EXT_VEC_NCPSG) < k.ne[1] && nsg < 4 {
        nsg *= 2;
    }
    nsg
}

fn flash_attn_ext_extra_pad_bytes(
    q: &Tensor,
    k: &Tensor,
    v: &Tensor,
    mask: Option<&Tensor>,
) -> Result<usize, String> {
    let has_mask = mask.is_some();
    let mask_bytes = if has_mask {
        ggml_type_size_for_type(TensorType::F16)
            * usize::try_from(mask.unwrap().ne[1] * mask.unwrap().ne[2] * mask.unwrap().ne[3])
                .map_err(|_| "flash_attn pad mask bytes overflow".to_string())?
    } else {
        0
    };
    // Official always reserves the non-vec pad width (NCPSG=64).
    let _ = q;
    let ncpsg = 64;
    Ok(
        usize::try_from(ncpsg).map_err(|_| "flash_attn ncpsg overflow".to_string())?
            * (k.nb[1]
                * usize::try_from(k.ne[2] * k.ne[3])
                    .map_err(|_| "flash_attn k dims overflow".to_string())?
                + v.nb[1]
                    * usize::try_from(v.ne[2] * v.ne[3])
                        .map_err(|_| "flash_attn v dims overflow".to_string())?
                + mask_bytes),
    )
}

fn flash_attn_ext_extra_blk_bytes(q: &Tensor, mask: Option<&Tensor>) -> Result<usize, String> {
    let Some(mask) = mask else {
        return Ok(0);
    };
    let nqptg = if flash_attn_ext_use_vec(q) {
        1_i64
    } else {
        8_i64
    };
    let ncpsg = if flash_attn_ext_use_vec(q) {
        32_i64
    } else {
        64_i64
    };
    let ne1 = (q.ne[1] + nqptg - 1) / nqptg;
    let ne0 = (mask.ne[0] + ncpsg - 1) / ncpsg;
    let bytes = usize::try_from(ne0 * ne1 * mask.ne[2] * mask.ne[3])
        .map_err(|_| "flash_attn blk bytes overflow".to_string())?;
    Ok(ggml_pad(bytes * std::mem::size_of::<i8>(), 32))
}

fn flash_attn_ext_extra_tmp_bytes(q: &Tensor, v: &Tensor) -> Result<usize, String> {
    let nwg = 32_i64;
    let ne01_max = q.ne[1].min(32);
    let items = ne01_max * q.ne[2] * q.ne[3] * nwg * (v.ne[0] + 2);
    Ok(ggml_type_size_for_type(TensorType::F32)
        * usize::try_from(items).map_err(|_| "flash_attn tmp bytes overflow".to_string())?)
}

fn mul_mat_id_extra_tpe_bytes(src0: &Tensor) -> Result<usize, String> {
    Ok(ggml_type_size_for_type(TensorType::I32)
        * usize::try_from(src0.ne[2]).map_err(|_| "mul_mat_id tpe bytes overflow".to_string())?)
}

fn default_flash_mask_shape(q: &Shape4, k: &Shape4) -> Result<Shape4, String> {
    let nb31 = (u64::try_from(k.ne[1])
        .map_err(|_| "flash_attn default mask ne1 overflow".to_string())?)
    .checked_mul(ggml_type_size_for_type(TensorType::F16) as u64)
    .ok_or_else(|| "flash_attn default mask nb31 overflow".to_string())?;
    let nb32 = nb31
        .checked_mul(
            u64::try_from(q.ne[1]).map_err(|_| "flash_attn default mask q overflow".to_string())?,
        )
        .ok_or_else(|| "flash_attn default mask nb32 overflow".to_string())?;
    Ok(Shape4 {
        ne: [k.ne[1], q.ne[1], 1, 1],
        nb: [
            ggml_type_size_for_type(TensorType::F16) as u64,
            nb31,
            nb32,
            nb32,
        ],
        numel: usize::try_from(k.ne[1])
            .unwrap_or(0)
            .saturating_mul(usize::try_from(q.ne[1]).unwrap_or(0)),
    })
}

fn parse_trailing_i32(value: &str, marker: &str) -> Result<i32, String> {
    value
        .rsplit_once(marker)
        .ok_or_else(|| format!("'{}' does not contain '{}'", value, marker))
        .and_then(|(_, tail)| {
            tail.parse::<i32>()
                .map_err(|err| format!("failed to parse integer from '{}': {}", value, err))
        })
}

fn bytes_of<T>(value: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts(value as *const T as *const u8, std::mem::size_of::<T>()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Context;
    use crate::core::InitParams;
    #[cfg(target_os = "macos")]
    use crate::core::{ScaleMode, SortOrder};
    #[cfg(target_os = "macos")]
    use makepad_ai_loader::quant::f16_to_f32;
    #[cfg(target_os = "macos")]
    use makepad_ai_loader::quant::f32_to_f16;
    use crate::graph::Graph;
    use crate::op::{Op, UnaryOp};
    #[cfg(target_os = "macos")]
    use crate::op::GluOp;
    use crate::tensor::{BufferUsage, TensorType};
    #[cfg(target_os = "macos")]
    use crate::tensor::ggml_row_size_for_type;

    #[test]
    fn shared_tail_policy_and_graph_tail_parity() -> crate::Result<()> {
        use crate::runtime::{build_hybrid_decode_graph_with_attention_key_count, plan_hybrid_decode_metal_tail_bytes};
        use BufferStorageMode::{Private, Shared};
        assert!(!MetalSharedTail::needs_alloc(None, 0, Private));
        assert!(MetalSharedTail::needs_alloc(None, 128, Private));
        assert!(!MetalSharedTail::needs_alloc(Some((128, Private)), 64, Private));
        assert!(MetalSharedTail::needs_alloc(Some((128, Private)), 256, Private));
        assert!(MetalSharedTail::needs_alloc(Some((128, Private)), 64, Shared));

        let features = MetalDeviceFeatures { has_bfloat: false, has_tensor: false, has_simdgroup_mm: true };
        for (kv, layers, moe, batch) in [
            (TensorType::Q8_0, 1, false, 32), (TensorType::F32, 1, false, 32),
            (TensorType::F16, 0, true, 64),
        ] {
            let (mut spec, weights) = crate::session::tests::scratch_fixture(layers, 16, 256, 256, kv, moe);
            if !moe {
                spec.layers.retain(|layer| matches!(layer, crate::runtime::HybridLayerSpec::Attention { .. }));
            }
            let planned = plan_hybrid_decode_metal_tail_bytes(&weights, &spec, batch, batch, 256, features)?;
            let mut ctx = Context::new(InitParams { mem_size: 0, mem_buffer: None, no_alloc: true });
            let mut ids = BTreeMap::new();
            for weight in weights {
                let dims: Vec<_> = weight.dimensions.iter().map(|&n| n as i64).collect();
                let id = ctx.new_named_tensor(&weight.name, weight.tensor_type, dims.len(), &dims, BufferUsage::Weights)
                    .map_err(crate::LlamaError::format)?;
                ids.insert(weight.name, id);
            }
            let decode = build_hybrid_decode_graph_with_attention_key_count(
                &mut ctx, &ids, &spec, None, batch, batch, 0, 256,
            )?;
            let prepared = prepare_graph(&ctx, &decode.graph, features).map_err(crate::LlamaError::format)?;
            assert!(prepared.tail_buffer_size > 0);
            assert_eq!(planned, prepared.tail_buffer_size, "tail parity for {kv:?}, moe={moe}");
        }
        Ok(())
    }

    #[test]
    fn prepare_graph_collects_bindings_and_tail_bytes() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let a = ctx
            .new_tensor_2d(TensorType::F32, 257, 4, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .new_tensor_2d(TensorType::I32, 257, 4, BufferUsage::Activations)
            .unwrap();

        {
            let tensor = ctx.tensor_mut(out).unwrap();
            tensor.op = Op::Argsort;
            tensor.src[0] = Some(a);
            tensor.set_op_param_i32(0, 0);
        }

        let mut graph = Graph::new();
        graph.add_leaf(a);
        graph.add_node(out);

        let prepared = prepare_graph(&ctx, &graph, MetalDeviceFeatures::default()).unwrap();
        assert_eq!(prepared.nodes.len(), 1);
        assert_eq!(prepared.bindings.len(), 2);
        assert!(prepared.tail_buffer_size >= ctx.tensor(out).unwrap().nbytes());
        assert!(prepared.main_buffer_size >= ctx.used_mem());
    }

    #[test]
    fn prepare_graph_reuses_dead_activation_ranges() {
        std::env::set_var("MAKEPAD_METAL_REUSE_COOLDOWN", "0");
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: true,
        });

        let rows = 64i64;
        let cols = 64i64;
        let leaf = ctx
            .new_tensor_2d(TensorType::F32, cols, rows, BufferUsage::Activations)
            .unwrap();
        let mut current = leaf;
        let mut nodes = Vec::new();
        for _ in 0..16 {
            current = ctx
                .unary(current, UnaryOp::Gelu, BufferUsage::Activations)
                .unwrap();
            nodes.push(current);
        }

        let mut graph = Graph::new();
        graph.add_leaf(leaf);
        for node in nodes {
            graph.add_node(node);
        }

        let prepared = prepare_graph(&ctx, &graph, MetalDeviceFeatures::default()).unwrap();
        let tensor_bytes = ctx.tensor(leaf).unwrap().nbytes();
        let naive = tensor_bytes.saturating_mul(17);
        assert!(
            prepared.main_buffer_size < naive / 2,
            "expected liveness reuse, got main_buffer_size={} naive={}",
            prepared.main_buffer_size,
            naive
        );
        assert!(prepared.main_buffer_size >= tensor_bytes);
    }

    #[test]
    fn prepare_graph_assigns_distinct_tail_offsets_for_temp_nodes() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let a = ctx
            .new_tensor_2d(TensorType::F32, 257, 4, BufferUsage::Activations)
            .unwrap();
        let sort = ctx.argsort(a, BufferUsage::Activations).unwrap();
        let topk = ctx.top_k(a, 8, BufferUsage::Activations).unwrap();

        let mut graph = Graph::new();
        graph.add_leaf(a);
        graph.add_node(sort);
        graph.add_node(topk);

        let prepared = prepare_graph(&ctx, &graph, MetalDeviceFeatures::default()).unwrap();
        assert_eq!(prepared.nodes.len(), 2);
        assert!(prepared.nodes[0].tail_offset_bytes < prepared.tail_buffer_size);
        assert!(prepared.nodes[1].tail_offset_bytes < prepared.tail_buffer_size);
        assert_ne!(
            prepared.nodes[0].tail_offset_bytes,
            prepared.nodes[1].tail_offset_bytes
        );
    }

    #[test]
    fn prepare_graph_resolves_view_offsets() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_2d(TensorType::F32, 16, 8, BufferUsage::Activations)
            .unwrap();
        let view = ctx
            .view(src, TensorType::F32, &[8, 8], &[4, 64], 32)
            .unwrap();
        {
            let tensor = ctx.tensor_mut(view).unwrap();
            tensor.op = Op::Cont;
            tensor.src[0] = Some(src);
        }

        let mut graph = Graph::new();
        graph.add_leaf(src);
        graph.add_node(view);

        let prepared = prepare_graph(&ctx, &graph, MetalDeviceFeatures::default()).unwrap();
        let src_offset = prepared.bindings.get(&src).unwrap().offset_bytes;
        let view_offset = prepared.bindings.get(&view).unwrap().offset_bytes;
        assert_eq!(view_offset, src_offset + 32);
    }

    #[test]
    fn prepare_graph_plans_unallocated_tensors_after_resident_region() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let resident = ctx
            .new_tensor_2d(TensorType::F32, 16, 8, BufferUsage::Weights)
            .unwrap();
        let resident_used_mem = ctx.used_mem();

        ctx.set_no_alloc(true);

        let input = ctx
            .new_tensor_2d(TensorType::F32, 16, 4, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .mul_mat(resident, input, BufferUsage::Activations)
            .unwrap();

        assert!(ctx.tensor(input).unwrap().data_offset.is_none());
        assert!(ctx.tensor(out).unwrap().data_offset.is_none());
        assert_eq!(ctx.used_mem(), resident_used_mem);

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, MetalDeviceFeatures::default()).unwrap();
        let input_binding = prepared.bindings.get(&input).unwrap();
        let out_binding = prepared.bindings.get(&out).unwrap();

        assert!(input_binding.offset_bytes >= ggml_pad(resident_used_mem, GGML_MEM_ALIGN));
        assert!(out_binding.offset_bytes > input_binding.offset_bytes);
        assert!(prepared.main_buffer_size > resident_used_mem);
    }

    #[cfg(target_os = "macos")]
    fn scale_chain_ctx(
        leaf_view_of_mid: bool,
    ) -> (Context, TensorId, TensorId, TensorId, Option<TensorId>, Graph) {
        // no_alloc so activations are planner-owned (CPU-arena tensors have
        // fixed offsets and are never released/reused).
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: true,
        });
        let input = ctx
            .new_tensor_1d(TensorType::F32, 8, BufferUsage::Activations)
            .unwrap();
        let mid = ctx.scale(input, 2.0, BufferUsage::Activations).unwrap();
        // Long enough that mid's slot passes the reuse cooldown (default 48)
        // and is handed back for reuse well before end of graph.
        let mut cur = mid;
        for _ in 0..60 {
            cur = ctx.scale(cur, 1.0, BufferUsage::Activations).unwrap();
        }
        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, cur).unwrap();
        let view = if leaf_view_of_mid {
            let view = ctx.view_1d(mid, 4, 0).unwrap();
            graph.add_leaf(view);
            Some(view)
        } else {
            None
        };
        (ctx, input, mid, cur, view, graph)
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn reclaimed_midgraph_readback_errors_instead_of_returning_clobbered_bytes() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let (ctx, input, mid, cur, _, graph) = scale_chain_ctx(false);
        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        assert!(
            prepared.reclaimed.contains(&mid),
            "test premise: the planner should reclaim the mid-graph tensor"
        );
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let values: Vec<f32> = (0..8).map(|i| i as f32 + 1.0).collect();
        let bytes = f32s_to_bytes(&values);
        let writes = [MetalGraphTensorWrite {
            tensor_id: input,
            bytes: &bytes,
        }];
        let err = session.execute(&ctx, &writes, &[cur, mid]).unwrap_err();
        assert!(
            err.contains("reclaimed"),
            "expected a reclaimed-readback error, got: {err}"
        );
        // The final output alone still reads fine.
        let execution = session.execute(&ctx, &writes, &[cur]).unwrap();
        let out = bytes_to_f32s(execution.outputs.get(&cur).unwrap());
        for (i, v) in out.iter().enumerate() {
            assert!((v - (i as f32 + 1.0) * 2.0).abs() < 1.0e-5);
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn leaf_view_pins_its_root_for_readback_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let (ctx, input, mid, cur, view, graph) = scale_chain_ctx(true);
        let view = view.unwrap();
        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        assert!(
            !prepared.reclaimed.contains(&mid),
            "add_leaf on a view of mid must pin mid itself"
        );
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let values: Vec<f32> = (0..8).map(|i| i as f32 + 1.0).collect();
        let bytes = f32s_to_bytes(&values);
        let writes = [MetalGraphTensorWrite {
            tensor_id: input,
            bytes: &bytes,
        }];
        let execution = session.execute(&ctx, &writes, &[cur, view, mid]).unwrap();
        let mid_out = bytes_to_f32s(execution.outputs.get(&mid).unwrap());
        for (i, v) in mid_out.iter().enumerate() {
            assert!(
                (v - (i as f32 + 1.0) * 2.0).abs() < 1.0e-5,
                "mid readback clobbered at {i}: {v}"
            );
        }
        let view_out = bytes_to_f32s(execution.outputs.get(&view).unwrap());
        assert_eq!(view_out.len(), 4);
        for (i, v) in view_out.iter().enumerate() {
            assert!((v - (i as f32 + 1.0) * 2.0).abs() < 1.0e-5);
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn host_read_leaf_inside_fusible_add_chain_is_not_fused_away() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: true,
        });
        let input = ctx
            .new_tensor_1d(TensorType::F32, 8, BufferUsage::Activations)
            .unwrap();
        let s1 = ctx
            .new_tensor_1d(TensorType::F32, 8, BufferUsage::Activations)
            .unwrap();
        let s2 = ctx
            .new_tensor_1d(TensorType::F32, 8, BufferUsage::Activations)
            .unwrap();
        let a = ctx
            .binary_like_a(Op::Add, input, s1, BufferUsage::Activations)
            .unwrap();
        let b = ctx
            .binary_like_a(Op::Add, a, s2, BufferUsage::Activations)
            .unwrap();
        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, b).unwrap();
        // Host-read the interior ADD: without leaf-aware use counts the
        // fused a+b kernel never writes a's dst and this read returned
        // uninitialized buffer bytes.
        graph.add_leaf(a);

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        assert!(
            prepared.nodes.iter().any(|node| node.output_id == a),
            "leaf'd interior add must survive as its own written output"
        );
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let input_values: Vec<f32> = (0..8).map(|i| i as f32).collect();
        let s1_values: Vec<f32> = (0..8).map(|i| 10.0 + i as f32).collect();
        let s2_values: Vec<f32> = (0..8).map(|i| 100.0 + i as f32).collect();
        let input_bytes = f32s_to_bytes(&input_values);
        let s1_bytes = f32s_to_bytes(&s1_values);
        let s2_bytes = f32s_to_bytes(&s2_values);
        let writes = [
            MetalGraphTensorWrite {
                tensor_id: input,
                bytes: &input_bytes,
            },
            MetalGraphTensorWrite {
                tensor_id: s1,
                bytes: &s1_bytes,
            },
            MetalGraphTensorWrite {
                tensor_id: s2,
                bytes: &s2_bytes,
            },
        ];
        let execution = session.execute(&ctx, &writes, &[a, b]).unwrap();
        let a_out = bytes_to_f32s(execution.outputs.get(&a).unwrap());
        let b_out = bytes_to_f32s(execution.outputs.get(&b).unwrap());
        for i in 0..8 {
            let expected_a = input_values[i] + s1_values[i];
            assert!(
                (a_out[i] - expected_a).abs() < 1.0e-5,
                "leaf'd interior add clobbered at {i}: {} != {expected_a}",
                a_out[i]
            );
            let expected_b = expected_a + s2_values[i];
            assert!((b_out[i] - expected_b).abs() < 1.0e-5);
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_rope_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_3d(TensorType::F32, 4, 1, 2, BufferUsage::Activations)
            .unwrap();
        let pos = ctx
            .new_tensor_1d(TensorType::I32, 2, BufferUsage::Activations)
            .unwrap();
        let rope = ctx.rope(src, pos, 4, 0, BufferUsage::Activations).unwrap();

        let src_values = vec![1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let pos_values = vec![0_i32, 1_i32];
        ctx.write_tensor_data(src, &f32s_to_bytes(&src_values))
            .unwrap();
        ctx.write_tensor_data(pos, &i32s_to_bytes(&pos_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, rope).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[rope]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&rope).unwrap());
        let expected = cpu_rope_norm_f32(&src_values, &pos_values, 4, 1, 2);

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "rope output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_rope_multi_single_token_consistently_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut full_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let d = 128_i64;
        let n_head = 8_i64;
        let n_tokens = 2_i64;

        let src_full = full_ctx
            .new_tensor_3d(
                TensorType::F32,
                d,
                n_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let pos_full = full_ctx
            .new_tensor_1d(TensorType::I32, 4 * n_tokens, BufferUsage::Activations)
            .unwrap();
        let rope_full = full_ctx
            .rope_multi(
                src_full,
                pos_full,
                None,
                32,
                [11, 11, 10, 0],
                crate::GGML_ROPE_TYPE_IMROPE,
                262_144,
                1_000_000.0,
                1.0,
                0.0,
                1.0,
                32.0,
                1.0,
                BufferUsage::Activations,
            )
            .unwrap();

        let src_full_values = patterned_f32s((d * n_head * n_tokens) as usize, 0.05, -0.002);
        full_ctx
            .write_tensor_data(src_full, &f32s_to_bytes(&src_full_values))
            .unwrap();
        full_ctx
            .write_tensor_data(pos_full, &i32s_to_bytes(&[0, 1, 0, 2, 0, 3, 0, 4]))
            .unwrap();

        let mut full_graph = Graph::new();
        full_graph
            .build_forward_expand(&full_ctx, rope_full)
            .unwrap();

        let full_prepared = prepare_graph(&full_ctx, &full_graph, runtime.features()).unwrap();
        let full_session = MetalGraphSession::from_runtime(
            runtime,
            &full_ctx,
            &full_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let full_execution = full_session.execute(&full_ctx, &[], &[rope_full]).unwrap();
        let full_values = bytes_to_f32s(full_execution.outputs.get(&rope_full).unwrap());
        let token_width = (d * n_head) as usize;
        let full_last_token = full_values[full_values.len() - token_width..].to_vec();

        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let mut step_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let src_step = step_ctx
            .new_tensor_3d(TensorType::F32, d, n_head, 1, BufferUsage::Activations)
            .unwrap();
        let pos_step = step_ctx
            .new_tensor_1d(TensorType::I32, 4, BufferUsage::Activations)
            .unwrap();
        let rope_step = step_ctx
            .rope_multi(
                src_step,
                pos_step,
                None,
                32,
                [11, 11, 10, 0],
                crate::GGML_ROPE_TYPE_IMROPE,
                262_144,
                1_000_000.0,
                1.0,
                0.0,
                1.0,
                32.0,
                1.0,
                BufferUsage::Activations,
            )
            .unwrap();

        let src_step_values = {
            let mut values = Vec::with_capacity(token_width);
            for head in 0..(n_head as usize) {
                let base_offset = token_width + head * (d as usize);
                values.extend_from_slice(&src_full_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        step_ctx
            .write_tensor_data(src_step, &f32s_to_bytes(&src_step_values))
            .unwrap();
        step_ctx
            .write_tensor_data(pos_step, &i32s_to_bytes(&[1, 2, 3, 4]))
            .unwrap();

        let mut step_graph = Graph::new();
        step_graph
            .build_forward_expand(&step_ctx, rope_step)
            .unwrap();

        let step_prepared = prepare_graph(&step_ctx, &step_graph, runtime.features()).unwrap();
        let step_session = MetalGraphSession::from_runtime(
            runtime,
            &step_ctx,
            &step_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let step_execution = step_session.execute(&step_ctx, &[], &[rope_step]).unwrap();
        let step_values = bytes_to_f32s(step_execution.outputs.get(&rope_step).unwrap());

        assert_eq!(step_values.len(), full_last_token.len());
        for (a, e) in step_values.iter().zip(full_last_token.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "rope_multi token1 mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_rope_multi_kv_head_shape_consistently_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut full_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let d = 128_i64;
        let n_head = 2_i64;
        let n_tokens = 2_i64;

        let src_full = full_ctx
            .new_tensor_3d(
                TensorType::F32,
                d,
                n_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let pos_full = full_ctx
            .new_tensor_1d(TensorType::I32, 4 * n_tokens, BufferUsage::Activations)
            .unwrap();
        let rope_full = full_ctx
            .rope_multi(
                src_full,
                pos_full,
                None,
                32,
                [11, 11, 10, 0],
                crate::GGML_ROPE_TYPE_IMROPE,
                262_144,
                1_000_000.0,
                1.0,
                0.0,
                1.0,
                32.0,
                1.0,
                BufferUsage::Activations,
            )
            .unwrap();

        let src_full_values = patterned_f32s((d * n_head * n_tokens) as usize, 0.02, 0.007);
        full_ctx
            .write_tensor_data(src_full, &f32s_to_bytes(&src_full_values))
            .unwrap();
        full_ctx
            .write_tensor_data(pos_full, &i32s_to_bytes(&[0, 1, 0, 2, 0, 3, 0, 4]))
            .unwrap();

        let mut full_graph = Graph::new();
        full_graph
            .build_forward_expand(&full_ctx, rope_full)
            .unwrap();

        let full_prepared = prepare_graph(&full_ctx, &full_graph, runtime.features()).unwrap();
        let full_session = MetalGraphSession::from_runtime(
            runtime,
            &full_ctx,
            &full_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let full_execution = full_session.execute(&full_ctx, &[], &[rope_full]).unwrap();
        let full_values = bytes_to_f32s(full_execution.outputs.get(&rope_full).unwrap());
        let token_width = (d * n_head) as usize;
        let full_last_token = full_values[full_values.len() - token_width..].to_vec();

        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let mut step_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let src_step = step_ctx
            .new_tensor_3d(TensorType::F32, d, n_head, 1, BufferUsage::Activations)
            .unwrap();
        let pos_step = step_ctx
            .new_tensor_1d(TensorType::I32, 4, BufferUsage::Activations)
            .unwrap();
        let rope_step = step_ctx
            .rope_multi(
                src_step,
                pos_step,
                None,
                32,
                [11, 11, 10, 0],
                crate::GGML_ROPE_TYPE_IMROPE,
                262_144,
                1_000_000.0,
                1.0,
                0.0,
                1.0,
                32.0,
                1.0,
                BufferUsage::Activations,
            )
            .unwrap();

        let src_step_values = {
            let mut values = Vec::with_capacity(token_width);
            for head in 0..(n_head as usize) {
                let base_offset = token_width + head * (d as usize);
                values.extend_from_slice(&src_full_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        step_ctx
            .write_tensor_data(src_step, &f32s_to_bytes(&src_step_values))
            .unwrap();
        step_ctx
            .write_tensor_data(pos_step, &i32s_to_bytes(&[1, 2, 3, 4]))
            .unwrap();

        let mut step_graph = Graph::new();
        step_graph
            .build_forward_expand(&step_ctx, rope_step)
            .unwrap();

        let step_prepared = prepare_graph(&step_ctx, &step_graph, runtime.features()).unwrap();
        let step_session = MetalGraphSession::from_runtime(
            runtime,
            &step_ctx,
            &step_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let step_execution = step_session.execute(&step_ctx, &[], &[rope_step]).unwrap();
        let step_values = bytes_to_f32s(step_execution.outputs.get(&rope_step).unwrap());

        assert_eq!(step_values.len(), full_last_token.len());
        for (a, e) in step_values.iter().zip(full_last_token.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "rope_multi kv-head token1 mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_rope_multi_on_interleaved_query_view_matches_contiguous_equivalent() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 8 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let d = 128_i64;
        let n_head = 8_i64;
        let n_tokens = 2_i64;
        let qg_full = ctx
            .new_tensor_2d(
                TensorType::F32,
                2 * d * n_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let q_cont = ctx
            .new_tensor_3d(
                TensorType::F32,
                d,
                n_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let positions = ctx
            .new_tensor_1d(TensorType::I32, 4 * n_tokens, BufferUsage::Activations)
            .unwrap();
        let q_interleaved = ctx
            .view_3d(
                qg_full,
                d,
                n_head,
                n_tokens,
                ggml_row_size_for_type(TensorType::F32, 2 * d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, 2 * d * n_head).unwrap(),
                0,
            )
            .unwrap();
        let rope_interleaved = ctx
            .rope_multi(
                q_interleaved,
                positions,
                None,
                32,
                [11, 11, 10, 0],
                crate::GGML_ROPE_TYPE_IMROPE,
                262_144,
                1_000_000.0,
                1.0,
                0.0,
                1.0,
                32.0,
                1.0,
                BufferUsage::Activations,
            )
            .unwrap();
        let rope_interleaved_dense = ctx.cont(rope_interleaved).unwrap();
        let rope_cont = ctx
            .rope_multi(
                q_cont,
                positions,
                None,
                32,
                [11, 11, 10, 0],
                crate::GGML_ROPE_TYPE_IMROPE,
                262_144,
                1_000_000.0,
                1.0,
                0.0,
                1.0,
                32.0,
                1.0,
                BufferUsage::Activations,
            )
            .unwrap();
        let rope_cont_dense = ctx.cont(rope_cont).unwrap();

        let q_values = patterned_f32s((d * n_head * n_tokens) as usize, -0.08, 0.003);
        let gate_values = patterned_f32s((d * n_head * n_tokens) as usize, 0.17, -0.002);
        let qg_values = interleave_query_gate_values(
            &q_values,
            &gate_values,
            d as usize,
            n_head as usize,
            n_tokens as usize,
        );
        ctx.write_tensor_data(qg_full, &f32s_to_bytes(&qg_values))
            .unwrap();
        ctx.write_tensor_data(q_cont, &f32s_to_bytes(&q_values))
            .unwrap();
        ctx.write_tensor_data(positions, &i32s_to_bytes(&[0, 10, 20, 30, 1, 11, 21, 31]))
            .unwrap();

        let mut graph = Graph::new();
        graph
            .build_forward_expand(&ctx, rope_interleaved_dense)
            .unwrap();
        graph.build_forward_expand(&ctx, rope_cont_dense).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let execution = session
            .execute(&ctx, &[], &[rope_interleaved_dense, rope_cont_dense])
            .unwrap();
        let interleaved_values =
            bytes_to_f32s(execution.outputs.get(&rope_interleaved_dense).unwrap());
        let cont_values = bytes_to_f32s(execution.outputs.get(&rope_cont_dense).unwrap());

        assert_eq!(interleaved_values.len(), cont_values.len());
        for (a, e) in interleaved_values.iter().zip(cont_values.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "interleaved rope mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_cont_on_interleaved_query_view_matches_contiguous_equivalent() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 4 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let d = 128_i64;
        let n_head = 8_i64;
        let n_tokens = 2_i64;
        let qg_full = ctx
            .new_tensor_2d(
                TensorType::F32,
                2 * d * n_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let q_cont = ctx
            .new_tensor_3d(
                TensorType::F32,
                d,
                n_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let q_interleaved = ctx
            .view_3d(
                qg_full,
                d,
                n_head,
                n_tokens,
                ggml_row_size_for_type(TensorType::F32, 2 * d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, 2 * d * n_head).unwrap(),
                0,
            )
            .unwrap();
        let q_interleaved_dense = ctx.cont(q_interleaved).unwrap();

        let q_values = patterned_f32s((d * n_head * n_tokens) as usize, -0.08, 0.003);
        let gate_values = patterned_f32s((d * n_head * n_tokens) as usize, 0.17, -0.002);
        let qg_values = interleave_query_gate_values(
            &q_values,
            &gate_values,
            d as usize,
            n_head as usize,
            n_tokens as usize,
        );
        ctx.write_tensor_data(qg_full, &f32s_to_bytes(&qg_values))
            .unwrap();
        ctx.write_tensor_data(q_cont, &f32s_to_bytes(&q_values))
            .unwrap();

        let mut graph = Graph::new();
        graph
            .build_forward_expand(&ctx, q_interleaved_dense)
            .unwrap();
        graph.build_forward_expand(&ctx, q_cont).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let execution = session
            .execute(&ctx, &[], &[q_interleaved_dense, q_cont])
            .unwrap();
        let interleaved_values =
            bytes_to_f32s(execution.outputs.get(&q_interleaved_dense).unwrap());
        let cont_values = bytes_to_f32s(execution.outputs.get(&q_cont).unwrap());

        assert_eq!(interleaved_values.len(), cont_values.len());
        for (a, e) in interleaved_values.iter().zip(cont_values.iter()) {
            assert!(
                (a - e).abs() < 1.0e-6,
                "interleaved cont mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_flash_attn_vec_on_interleaved_query_rope_matches_contiguous_equivalent() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 16 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let d = 128_i64;
        let n_head = 8_i64;
        let n_kv_head = 2_i64;
        let n_tokens = 2_i64;
        let qg_full = ctx
            .new_tensor_2d(
                TensorType::F32,
                2 * d * n_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let q_cont = ctx
            .new_tensor_3d(
                TensorType::F32,
                d,
                n_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let k_base = ctx
            .new_tensor_3d(
                TensorType::F32,
                d,
                n_kv_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let v_base = ctx
            .new_tensor_3d(
                TensorType::F32,
                d,
                n_kv_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let positions = ctx
            .new_tensor_1d(TensorType::I32, 4 * n_tokens, BufferUsage::Activations)
            .unwrap();
        let mask = ctx
            .new_tensor_4d(
                TensorType::F16,
                n_tokens,
                n_tokens,
                1,
                1,
                BufferUsage::Activations,
            )
            .unwrap();
        let q_interleaved = ctx
            .view_3d(
                qg_full,
                d,
                n_head,
                n_tokens,
                ggml_row_size_for_type(TensorType::F32, 2 * d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, 2 * d * n_head).unwrap(),
                0,
            )
            .unwrap();
        let q_interleaved_rope = ctx
            .rope_multi(
                q_interleaved,
                positions,
                None,
                32,
                [11, 11, 10, 0],
                crate::GGML_ROPE_TYPE_IMROPE,
                262_144,
                1_000_000.0,
                1.0,
                0.0,
                1.0,
                32.0,
                1.0,
                BufferUsage::Activations,
            )
            .unwrap();
        let q_cont_rope = ctx
            .rope_multi(
                q_cont,
                positions,
                None,
                32,
                [11, 11, 10, 0],
                crate::GGML_ROPE_TYPE_IMROPE,
                262_144,
                1_000_000.0,
                1.0,
                0.0,
                1.0,
                32.0,
                1.0,
                BufferUsage::Activations,
            )
            .unwrap();
        let k_rope = ctx
            .rope_multi(
                k_base,
                positions,
                None,
                32,
                [11, 11, 10, 0],
                crate::GGML_ROPE_TYPE_IMROPE,
                262_144,
                1_000_000.0,
                1.0,
                0.0,
                1.0,
                32.0,
                1.0,
                BufferUsage::Activations,
            )
            .unwrap();
        let q_interleaved_attn =
            build_flash_attn_like_mha(&mut ctx, q_interleaved_rope, k_rope, v_base, Some(mask))
                .unwrap();
        let q_cont_attn =
            build_flash_attn_like_mha(&mut ctx, q_cont_rope, k_rope, v_base, Some(mask)).unwrap();

        let q_values = patterned_f32s((d * n_head * n_tokens) as usize, -0.12, 0.0025);
        let gate_values = patterned_f32s((d * n_head * n_tokens) as usize, 0.09, -0.0015);
        let qg_values = interleave_query_gate_values(
            &q_values,
            &gate_values,
            d as usize,
            n_head as usize,
            n_tokens as usize,
        );
        let k_values = patterned_f32s((d * n_kv_head * n_tokens) as usize, 0.15, -0.006);
        let v_values = patterned_f32s((d * n_kv_head * n_tokens) as usize, -0.05, 0.008);
        let neg_inf = f32_to_f16(f32::NEG_INFINITY);
        let zero = f32_to_f16(0.0);
        let mask_values = [zero, neg_inf, zero, zero];
        let mask_bytes = mask_values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect::<Vec<_>>();

        ctx.write_tensor_data(qg_full, &f32s_to_bytes(&qg_values))
            .unwrap();
        ctx.write_tensor_data(q_cont, &f32s_to_bytes(&q_values))
            .unwrap();
        ctx.write_tensor_data(k_base, &f32s_to_bytes(&k_values))
            .unwrap();
        ctx.write_tensor_data(v_base, &f32s_to_bytes(&v_values))
            .unwrap();
        ctx.write_tensor_data(positions, &i32s_to_bytes(&[0, 10, 20, 30, 1, 11, 21, 31]))
            .unwrap();
        ctx.write_tensor_data(mask, &mask_bytes).unwrap();

        let mut graph = Graph::new();
        graph
            .build_forward_expand(&ctx, q_interleaved_attn)
            .unwrap();
        graph.build_forward_expand(&ctx, q_cont_attn).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let execution = session
            .execute(&ctx, &[], &[q_interleaved_attn, q_cont_attn])
            .unwrap();
        let interleaved_values = bytes_to_f32s(execution.outputs.get(&q_interleaved_attn).unwrap());
        let cont_values = bytes_to_f32s(execution.outputs.get(&q_cont_attn).unwrap());

        assert_eq!(interleaved_values.len(), cont_values.len());
        for (a, e) in interleaved_values.iter().zip(cont_values.iter()) {
            assert!(
                (a - e).abs() < 2.0e-3,
                "interleaved flash_attn mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_rms_norm_mul_single_token_consistently_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut full_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let d = 128_i64;
        let n_head = 8_i64;
        let n_tokens = 2_i64;
        let eps = 1.0e-6f32;

        let src_full = full_ctx
            .new_tensor_3d(
                TensorType::F32,
                d,
                n_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let weight = full_ctx
            .new_tensor_2d(TensorType::F32, d, n_head, BufferUsage::Weights)
            .unwrap();
        let norm_full = full_ctx
            .rms_norm_eps(src_full, eps, BufferUsage::Activations)
            .unwrap();
        let scaled_full = full_ctx
            .binary_like_a(Op::Mul, norm_full, weight, BufferUsage::Activations)
            .unwrap();

        let src_full_values = patterned_f32s((d * n_head * n_tokens) as usize, -0.1, 0.003);
        let weight_values = patterned_f32s((d * n_head) as usize, 0.5, -0.001);
        full_ctx
            .write_tensor_data(src_full, &f32s_to_bytes(&src_full_values))
            .unwrap();
        full_ctx
            .write_tensor_data(weight, &f32s_to_bytes(&weight_values))
            .unwrap();

        let mut full_graph = Graph::new();
        full_graph
            .build_forward_expand(&full_ctx, scaled_full)
            .unwrap();

        let full_prepared = prepare_graph(&full_ctx, &full_graph, runtime.features()).unwrap();
        let full_session = MetalGraphSession::from_runtime(
            runtime,
            &full_ctx,
            &full_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let full_execution = full_session
            .execute(&full_ctx, &[], &[scaled_full])
            .unwrap();
        let full_values = bytes_to_f32s(full_execution.outputs.get(&scaled_full).unwrap());
        let token_width = (d * n_head) as usize;
        let full_last_token = full_values[full_values.len() - token_width..].to_vec();

        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let mut step_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let src_step = step_ctx
            .new_tensor_3d(TensorType::F32, d, n_head, 1, BufferUsage::Activations)
            .unwrap();
        let weight_step = step_ctx
            .new_tensor_2d(TensorType::F32, d, n_head, BufferUsage::Weights)
            .unwrap();
        let norm_step = step_ctx
            .rms_norm_eps(src_step, eps, BufferUsage::Activations)
            .unwrap();
        let scaled_step = step_ctx
            .binary_like_a(Op::Mul, norm_step, weight_step, BufferUsage::Activations)
            .unwrap();

        let src_step_values = {
            let mut values = Vec::with_capacity(token_width);
            for head in 0..(n_head as usize) {
                let base_offset = token_width + head * (d as usize);
                values.extend_from_slice(&src_full_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        step_ctx
            .write_tensor_data(src_step, &f32s_to_bytes(&src_step_values))
            .unwrap();
        step_ctx
            .write_tensor_data(weight_step, &f32s_to_bytes(&weight_values))
            .unwrap();

        let mut step_graph = Graph::new();
        step_graph
            .build_forward_expand(&step_ctx, scaled_step)
            .unwrap();

        let step_prepared = prepare_graph(&step_ctx, &step_graph, runtime.features()).unwrap();
        let step_session = MetalGraphSession::from_runtime(
            runtime,
            &step_ctx,
            &step_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let step_execution = step_session
            .execute(&step_ctx, &[], &[scaled_step])
            .unwrap();
        let step_values = bytes_to_f32s(step_execution.outputs.get(&scaled_step).unwrap());

        assert_eq!(step_values.len(), full_last_token.len());
        for (a, e) in step_values.iter().zip(full_last_token.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "rms_norm_mul token1 mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_rms_norm_mul_on_interleaved_query_view_single_token_consistently() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let d = 128_i64;
        let n_head = 8_i64;
        let n_tokens = 2_i64;
        let eps = 1.0e-6f32;
        let token_width = (d * n_head) as usize;

        let mut full_ctx = Context::new(InitParams {
            mem_size: 8 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let qg_full = full_ctx
            .new_tensor_2d(
                TensorType::F32,
                2 * d * n_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let q_cont = full_ctx
            .new_tensor_3d(
                TensorType::F32,
                d,
                n_head,
                n_tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let weight = full_ctx
            .new_tensor_1d(TensorType::F32, d, BufferUsage::Weights)
            .unwrap();
        let q_interleaved = full_ctx
            .view_3d(
                qg_full,
                d,
                n_head,
                n_tokens,
                ggml_row_size_for_type(TensorType::F32, 2 * d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, 2 * d * n_head).unwrap(),
                0,
            )
            .unwrap();
        let interleaved_norm = full_ctx
            .rms_norm_eps(q_interleaved, eps, BufferUsage::Activations)
            .unwrap();
        let interleaved_scaled = full_ctx
            .binary_like_a(Op::Mul, interleaved_norm, weight, BufferUsage::Activations)
            .unwrap();
        let cont_norm = full_ctx
            .rms_norm_eps(q_cont, eps, BufferUsage::Activations)
            .unwrap();
        let cont_scaled = full_ctx
            .binary_like_a(Op::Mul, cont_norm, weight, BufferUsage::Activations)
            .unwrap();

        let q_values = patterned_f32s((d * n_head * n_tokens) as usize, -0.08, 0.003);
        let gate_values = patterned_f32s((d * n_head * n_tokens) as usize, 0.17, -0.002);
        let qg_values = interleave_query_gate_values(
            &q_values,
            &gate_values,
            d as usize,
            n_head as usize,
            n_tokens as usize,
        );
        let weight_values = patterned_f32s(d as usize, 0.5, -0.001);
        full_ctx
            .write_tensor_data(qg_full, &f32s_to_bytes(&qg_values))
            .unwrap();
        full_ctx
            .write_tensor_data(q_cont, &f32s_to_bytes(&q_values))
            .unwrap();
        full_ctx
            .write_tensor_data(weight, &f32s_to_bytes(&weight_values))
            .unwrap();

        let mut full_graph = Graph::new();
        full_graph
            .build_forward_expand(&full_ctx, interleaved_norm)
            .unwrap();
        full_graph
            .build_forward_expand(&full_ctx, cont_norm)
            .unwrap();
        full_graph
            .build_forward_expand(&full_ctx, interleaved_scaled)
            .unwrap();
        full_graph
            .build_forward_expand(&full_ctx, cont_scaled)
            .unwrap();

        let full_prepared = prepare_graph(&full_ctx, &full_graph, runtime.features()).unwrap();
        let full_session = MetalGraphSession::from_runtime(
            runtime,
            &full_ctx,
            &full_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let full_execution = full_session
            .execute(
                &full_ctx,
                &[],
                &[interleaved_norm, cont_norm, interleaved_scaled, cont_scaled],
            )
            .unwrap();
        let full_interleaved_norm =
            bytes_to_f32s(full_execution.outputs.get(&interleaved_norm).unwrap());
        let full_cont_norm = bytes_to_f32s(full_execution.outputs.get(&cont_norm).unwrap());
        let full_interleaved =
            bytes_to_f32s(full_execution.outputs.get(&interleaved_scaled).unwrap());
        let full_cont = bytes_to_f32s(full_execution.outputs.get(&cont_scaled).unwrap());

        assert_eq!(full_interleaved_norm.len(), full_cont_norm.len());
        for (a, e) in full_interleaved_norm.iter().zip(full_cont_norm.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "full interleaved rms_norm mismatch: actual={} expected={}",
                a,
                e
            );
        }
        assert_eq!(full_interleaved.len(), full_cont.len());
        for (a, e) in full_interleaved.iter().zip(full_cont.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "full interleaved rms_norm_mul mismatch: actual={} expected={}",
                a,
                e
            );
        }
        let full_last_token = full_interleaved[full_interleaved.len() - token_width..].to_vec();

        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let mut step_ctx = Context::new(InitParams {
            mem_size: 4 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let qg_step = step_ctx
            .new_tensor_2d(TensorType::F32, 2 * d * n_head, 1, BufferUsage::Activations)
            .unwrap();
        let q_cont_step = step_ctx
            .new_tensor_3d(TensorType::F32, d, n_head, 1, BufferUsage::Activations)
            .unwrap();
        let weight_step = step_ctx
            .new_tensor_1d(TensorType::F32, d, BufferUsage::Weights)
            .unwrap();
        let q_interleaved_step = step_ctx
            .view_3d(
                qg_step,
                d,
                n_head,
                1,
                ggml_row_size_for_type(TensorType::F32, 2 * d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, 2 * d * n_head).unwrap(),
                0,
            )
            .unwrap();
        let interleaved_norm_step = step_ctx
            .rms_norm_eps(q_interleaved_step, eps, BufferUsage::Activations)
            .unwrap();
        let interleaved_scaled_step = step_ctx
            .binary_like_a(
                Op::Mul,
                interleaved_norm_step,
                weight_step,
                BufferUsage::Activations,
            )
            .unwrap();
        let cont_norm_step = step_ctx
            .rms_norm_eps(q_cont_step, eps, BufferUsage::Activations)
            .unwrap();
        let cont_scaled_step = step_ctx
            .binary_like_a(
                Op::Mul,
                cont_norm_step,
                weight_step,
                BufferUsage::Activations,
            )
            .unwrap();

        let q_step_values = {
            let mut values = Vec::with_capacity(token_width);
            for head in 0..(n_head as usize) {
                let base_offset = token_width + head * (d as usize);
                values.extend_from_slice(&q_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let gate_step_values = {
            let mut values = Vec::with_capacity(token_width);
            for head in 0..(n_head as usize) {
                let base_offset = token_width + head * (d as usize);
                values.extend_from_slice(&gate_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let qg_step_values = interleave_query_gate_values(
            &q_step_values,
            &gate_step_values,
            d as usize,
            n_head as usize,
            1,
        );
        step_ctx
            .write_tensor_data(qg_step, &f32s_to_bytes(&qg_step_values))
            .unwrap();
        step_ctx
            .write_tensor_data(q_cont_step, &f32s_to_bytes(&q_step_values))
            .unwrap();
        step_ctx
            .write_tensor_data(weight_step, &f32s_to_bytes(&weight_values))
            .unwrap();

        let mut step_graph = Graph::new();
        step_graph
            .build_forward_expand(&step_ctx, interleaved_norm_step)
            .unwrap();
        step_graph
            .build_forward_expand(&step_ctx, cont_norm_step)
            .unwrap();
        step_graph
            .build_forward_expand(&step_ctx, interleaved_scaled_step)
            .unwrap();
        step_graph
            .build_forward_expand(&step_ctx, cont_scaled_step)
            .unwrap();

        let step_prepared = prepare_graph(&step_ctx, &step_graph, runtime.features()).unwrap();
        let step_session = MetalGraphSession::from_runtime(
            runtime,
            &step_ctx,
            &step_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let step_execution = step_session
            .execute(
                &step_ctx,
                &[],
                &[
                    interleaved_norm_step,
                    cont_norm_step,
                    interleaved_scaled_step,
                    cont_scaled_step,
                ],
            )
            .unwrap();
        let step_interleaved_norm =
            bytes_to_f32s(step_execution.outputs.get(&interleaved_norm_step).unwrap());
        let step_cont_norm = bytes_to_f32s(step_execution.outputs.get(&cont_norm_step).unwrap());
        let step_interleaved = bytes_to_f32s(
            step_execution
                .outputs
                .get(&interleaved_scaled_step)
                .unwrap(),
        );
        let step_cont = bytes_to_f32s(step_execution.outputs.get(&cont_scaled_step).unwrap());

        assert_eq!(step_interleaved_norm.len(), step_cont_norm.len());
        for (a, e) in step_interleaved_norm.iter().zip(step_cont_norm.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "step interleaved rms_norm mismatch: actual={} expected={}",
                a,
                e
            );
        }
        assert_eq!(step_interleaved.len(), step_cont.len());
        assert_eq!(step_interleaved.len(), full_last_token.len());
        for (a, e) in step_interleaved.iter().zip(step_cont.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "step interleaved rms_norm_mul mismatch: actual={} expected={}",
                a,
                e
            );
        }
        for (a, e) in step_interleaved.iter().zip(full_last_token.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "step token rms_norm_mul mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    /// Regression: the non-flat unary path (chosen for 32768+ elements or
    /// non-contiguous sources) must cover full rows. Its kernel decomposes
    /// tgpig.x into (ne0-chunk, row); a dispatch that sized the grid as just
    /// ne01 silently left everything past a row's first threadgroup-width
    /// unwritten — which corrupted qwen35 batched prefill at n_tokens >= 4
    /// (silu over [8192, n] crosses 32768 elements exactly at n = 4).
    #[test]
    #[cfg(target_os = "macos")]
    fn executes_unary_large_rows_on_metal_when_available() {
        for (ne0, ne1) in [(8192_i64, 4_i64), (8192, 5), (4096, 16), (511, 65)] {
            let runtime = MetalRuntime::new().expect("a working Metal device is required");
            let mut ctx = Context::new(InitParams {
                mem_size: 16 << 20,
                mem_buffer: None,
                no_alloc: false,
            });
            let src = ctx
                .new_tensor_2d(TensorType::F32, ne0, ne1, BufferUsage::Activations)
                .unwrap();
            let out = ctx.unary(src, UnaryOp::Silu, BufferUsage::Activations).unwrap();
            let values: Vec<f32> = (0..ne0 * ne1)
                .map(|i| ((i as f32 + 0.37) * 0.618_034).fract() * 8.0 - 4.0)
                .collect();
            ctx.write_tensor_data(src, &f32s_to_bytes(&values)).unwrap();

            let mut graph = Graph::new();
            graph.build_forward_expand(&ctx, out).unwrap();
            let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
            let session = MetalGraphSession::from_runtime(
                runtime,
                &ctx,
                &prepared,
                BufferStorageMode::Shared,
                BufferStorageMode::Shared,
            )
            .unwrap();
            let execution = session.execute(&ctx, &[], &[out]).unwrap();
            let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
            for (index, (a, x)) in actual.iter().zip(values.iter()).enumerate() {
                let expect = x / (1.0 + (-x).exp());
                assert!(
                    (a - expect).abs() < 1.0e-5,
                    "unary silu [{ne0}x{ne1}] mismatch at {index}: actual={a} expected={expect}"
                );
            }
            eprintln!("unary large rows ok: [{ne0}x{ne1}]");
        }
    }

    /// Replicates the qwen35 delta-net conv stage — concat of carried conv
    /// states with the transposed projection, then ssm_conv — for a range of
    /// token counts, checked against a direct CPU convolution.
    #[test]
    #[cfg(target_os = "macos")]
    fn executes_ssm_conv_concat_token_counts_on_metal_when_available() {
        let d_conv = 4_i64;
        let d_inner = 8192_i64;
        let n_seqs = 1_i64;
        for n_tokens in 1..=8_i64 {
            let runtime = MetalRuntime::new().expect("a working Metal device is required");
            let mut ctx = Context::new(InitParams {
                mem_size: 64 << 20,
                mem_buffer: None,
                no_alloc: false,
            });
            let states = ctx
                .new_tensor_3d(
                    TensorType::F32,
                    d_conv - 1,
                    d_inner,
                    n_seqs,
                    BufferUsage::Activations,
                )
                .unwrap();
            let qkv = ctx
                .new_tensor_3d(
                    TensorType::F32,
                    d_inner,
                    n_tokens,
                    n_seqs,
                    BufferUsage::Activations,
                )
                .unwrap();
            let kernel = ctx
                .new_tensor_2d(TensorType::F32, d_conv, d_inner, BufferUsage::Weights)
                .unwrap();

            let qkv_t = ctx.transpose(qkv).unwrap();
            let conv_input = ctx
                .concat(states, qkv_t, 0, BufferUsage::Activations)
                .unwrap();
            let conv_out = ctx
                .ssm_conv(conv_input, kernel, BufferUsage::Activations)
                .unwrap();

            let bounded = |len: usize, salt: f32| -> Vec<f32> {
                (0..len)
                    .map(|i| ((i as f32 + salt) * 0.618_034).fract() * 0.6 - 0.3)
                    .collect()
            };
            let states_values = bounded(((d_conv - 1) * d_inner) as usize, 0.13);
            let qkv_values = bounded((d_inner * n_tokens) as usize, 0.57);
            let kernel_values = bounded((d_conv * d_inner) as usize, 0.91);
            ctx.write_tensor_data(states, &f32s_to_bytes(&states_values))
                .unwrap();
            ctx.write_tensor_data(qkv, &f32s_to_bytes(&qkv_values))
                .unwrap();
            ctx.write_tensor_data(kernel, &f32s_to_bytes(&kernel_values))
                .unwrap();

            let mut graph = Graph::new();
            graph.build_forward_expand(&ctx, conv_out).unwrap();
            let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
            let session = MetalGraphSession::from_runtime(
                runtime,
                &ctx,
                &prepared,
                BufferStorageMode::Shared,
                BufferStorageMode::Shared,
            )
            .unwrap();
            let execution = session.execute(&ctx, &[], &[conv_out]).unwrap();
            let actual = bytes_to_f32s(execution.outputs.get(&conv_out).unwrap());

            // CPU reference straight from the definition. Time index i of the
            // conv window reads carried state for i < d_conv-1 and the token
            // stream after: in[i][c] = i < 3 ? states[i][c] : qkv[c][i-3].
            let read_in = |i: i64, c: i64| -> f32 {
                if i < d_conv - 1 {
                    states_values[(c * (d_conv - 1) + i) as usize]
                } else {
                    qkv_values[((i - (d_conv - 1)) * d_inner + c) as usize]
                }
            };
            let mut mismatches = 0usize;
            let mut first_report = String::new();
            for t in 0..n_tokens {
                for c in 0..d_inner {
                    let mut sum = 0.0f32;
                    for k in 0..d_conv {
                        sum += read_in(t + k, c) * kernel_values[(c * d_conv + k) as usize];
                    }
                    let actual_value = actual[(t * d_inner + c) as usize];
                    if (actual_value - sum).abs() > 1.0e-4 {
                        if mismatches == 0 {
                            first_report = format!(
                                "first mismatch at token {t} channel {c}: actual={actual_value} expected={sum}"
                            );
                        }
                        mismatches += 1;
                    }
                }
            }
            assert_eq!(
                mismatches, 0,
                "ssm_conv concat n_tokens={n_tokens}: {mismatches} mismatches of {} ({first_report})",
                (n_tokens * d_inner)
            );
            eprintln!("ssm_conv concat ok: n_tokens={n_tokens}");
        }
    }

    /// The full qwen35 conv-state chain: carried states come out of a cache
    /// row (get_rows + view), join the token stream (concat with a transposed
    /// projection), feed ssm_conv, and the last window is written back into
    /// the same cache row (view + cont + set_rows). The write-back shares a
    /// buffer with the read, so ordering and aliasing must hold up at every
    /// token count.
    #[test]
    #[cfg(target_os = "macos")]
    fn executes_ssm_conv_cache_chain_token_counts_on_metal_when_available() {
        let d_conv = 4_i64;
        let d_inner = 8192_i64;
        let n_seqs = 1_i64;
        let conv_prefix = d_conv - 1;
        let r_width = conv_prefix * d_inner;
        for n_tokens in 1..=8_i64 {
            let runtime = MetalRuntime::new().expect("a working Metal device is required");
            let mut ctx = Context::new(InitParams {
                mem_size: 64 << 20,
                mem_buffer: None,
                no_alloc: false,
            });
            let rs = |n: i64| ggml_row_size_for_type(TensorType::F32, n).unwrap();

            let r_cache = ctx
                .new_tensor_2d(TensorType::F32, r_width, n_seqs, BufferUsage::State)
                .unwrap();
            let state_rows = ctx
                .new_tensor_1d(TensorType::I32, 1, BufferUsage::Activations)
                .unwrap();
            let qkv = ctx
                .new_tensor_3d(
                    TensorType::F32,
                    d_inner,
                    n_tokens,
                    n_seqs,
                    BufferUsage::Activations,
                )
                .unwrap();
            let kernel = ctx
                .new_tensor_2d(TensorType::F32, d_conv, d_inner, BufferUsage::Weights)
                .unwrap();

            let active_r_cache = ctx
                .get_rows(r_cache, state_rows, BufferUsage::State)
                .unwrap();
            let conv_states = ctx
                .view_3d(
                    active_r_cache,
                    conv_prefix,
                    d_inner,
                    n_seqs,
                    rs(conv_prefix),
                    rs(r_width),
                    0,
                )
                .unwrap();
            let qkv_t = ctx.transpose(qkv).unwrap();
            let conv_input = ctx
                .concat(conv_states, qkv_t, 0, BufferUsage::Activations)
                .unwrap();
            let conv_input_tensor = ctx.tensor(conv_input).unwrap().clone();
            let last_conv_states = ctx
                .view_3d(
                    conv_input,
                    conv_prefix,
                    d_inner,
                    n_seqs,
                    conv_input_tensor.nb[1],
                    conv_input_tensor.nb[2],
                    rs(n_tokens),
                )
                .unwrap();
            let last_conv_states_rows = ctx.cont_2d(last_conv_states, r_width, n_seqs).unwrap();
            let r_cache_update = ctx
                .set_rows(r_cache, last_conv_states_rows, state_rows, BufferUsage::State)
                .unwrap();
            let conv_out = ctx
                .ssm_conv(conv_input, kernel, BufferUsage::Activations)
                .unwrap();

            let bounded = |len: usize, salt: f32| -> Vec<f32> {
                (0..len)
                    .map(|i| ((i as f32 + salt) * 0.618_034).fract() * 0.6 - 0.3)
                    .collect()
            };
            let cache_values = bounded(r_width as usize, 0.13);
            let qkv_values = bounded((d_inner * n_tokens) as usize, 0.57);
            let kernel_values = bounded((d_conv * d_inner) as usize, 0.91);
            ctx.write_tensor_data(r_cache, &f32s_to_bytes(&cache_values))
                .unwrap();
            ctx.write_tensor_data(state_rows, &{
                let mut bytes = Vec::new();
                bytes.extend_from_slice(&0_i32.to_le_bytes());
                bytes
            })
            .unwrap();
            ctx.write_tensor_data(qkv, &f32s_to_bytes(&qkv_values))
                .unwrap();
            ctx.write_tensor_data(kernel, &f32s_to_bytes(&kernel_values))
                .unwrap();

            let mut graph = Graph::new();
            graph.build_forward_expand(&ctx, conv_out).unwrap();
            graph.build_forward_expand(&ctx, r_cache_update).unwrap();
            let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
            let session = MetalGraphSession::from_runtime(
                runtime,
                &ctx,
                &prepared,
                BufferStorageMode::Shared,
                BufferStorageMode::Shared,
            )
            .unwrap();
            let execution = session
                .execute(&ctx, &[], &[conv_out, r_cache_update])
                .unwrap();
            let actual = bytes_to_f32s(execution.outputs.get(&conv_out).unwrap());
            let updated_cache = bytes_to_f32s(execution.outputs.get(&r_cache_update).unwrap());

            // The conv-state layout in the cache row is [conv_prefix] per
            // channel: cache[c * conv_prefix + i] is time step i for channel c.
            let read_in = |i: i64, c: i64| -> f32 {
                if i < conv_prefix {
                    cache_values[(c * conv_prefix + i) as usize]
                } else {
                    qkv_values[((i - conv_prefix) * d_inner + c) as usize]
                }
            };
            let mut mismatches = 0usize;
            let mut first_report = String::new();
            for t in 0..n_tokens {
                for c in 0..d_inner {
                    let mut sum = 0.0f32;
                    for k in 0..d_conv {
                        sum += read_in(t + k, c) * kernel_values[(c * d_conv + k) as usize];
                    }
                    let actual_value = actual[(t * d_inner + c) as usize];
                    if (actual_value - sum).abs() > 1.0e-4 {
                        if mismatches == 0 {
                            first_report = format!(
                                "first mismatch at token {t} channel {c}: actual={actual_value} expected={sum}"
                            );
                        }
                        mismatches += 1;
                    }
                }
            }
            assert_eq!(
                mismatches, 0,
                "ssm_conv cache chain n_tokens={n_tokens}: {mismatches} conv mismatches ({first_report})"
            );

            let mut cache_mismatches = 0usize;
            for c in 0..d_inner {
                for i in 0..conv_prefix {
                    let expect = read_in(n_tokens + i, c);
                    let actual_value = updated_cache[(c * conv_prefix + i) as usize];
                    if (actual_value - expect).abs() > 1.0e-5 {
                        cache_mismatches += 1;
                    }
                }
            }
            assert_eq!(
                cache_mismatches, 0,
                "ssm_conv cache chain n_tokens={n_tokens}: {cache_mismatches} cache write-back mismatches"
            );
            eprintln!("ssm_conv cache chain ok: n_tokens={n_tokens}");
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_ssm_conv_multi_token_consistently_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let d_conv = 4_i64;
        let d_inner = 4096_i64;
        let n_tokens = 2_i64;
        let n_seqs = 1_i64;
        let src_tokens = d_conv - 1 + n_tokens;

        let mut full_ctx = Context::new(InitParams {
            mem_size: 32 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let src_full = full_ctx
            .new_tensor_3d(
                TensorType::F32,
                src_tokens,
                d_inner,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let kernel = full_ctx
            .new_tensor_2d(TensorType::F32, d_conv, d_inner, BufferUsage::Weights)
            .unwrap();
        let conv_full = full_ctx
            .ssm_conv(src_full, kernel, BufferUsage::Activations)
            .unwrap();
        let silu_full = full_ctx
            .unary(conv_full, UnaryOp::Silu, BufferUsage::Activations)
            .unwrap();

        let src_full_values =
            patterned_f32s((src_tokens * d_inner * n_seqs) as usize, -0.11, 0.0007);
        let kernel_values = patterned_f32s((d_conv * d_inner) as usize, 0.09, -0.0005);
        full_ctx
            .write_tensor_data(src_full, &f32s_to_bytes(&src_full_values))
            .unwrap();
        full_ctx
            .write_tensor_data(kernel, &f32s_to_bytes(&kernel_values))
            .unwrap();

        let mut full_graph = Graph::new();
        full_graph
            .build_forward_expand(&full_ctx, conv_full)
            .unwrap();
        full_graph
            .build_forward_expand(&full_ctx, silu_full)
            .unwrap();

        let full_prepared = prepare_graph(&full_ctx, &full_graph, runtime.features()).unwrap();
        let full_session = MetalGraphSession::from_runtime(
            runtime,
            &full_ctx,
            &full_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let full_execution = full_session
            .execute(&full_ctx, &[], &[conv_full, silu_full])
            .unwrap();
        let full_conv_values = bytes_to_f32s(full_execution.outputs.get(&conv_full).unwrap());
        let full_silu_values = bytes_to_f32s(full_execution.outputs.get(&silu_full).unwrap());

        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let mut step_ctx = Context::new(InitParams {
            mem_size: 32 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let src_step = step_ctx
            .new_tensor_3d(
                TensorType::F32,
                d_conv,
                d_inner,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let kernel_step = step_ctx
            .new_tensor_2d(TensorType::F32, d_conv, d_inner, BufferUsage::Weights)
            .unwrap();
        let conv_step = step_ctx
            .ssm_conv(src_step, kernel_step, BufferUsage::Activations)
            .unwrap();
        let silu_step = step_ctx
            .unary(conv_step, UnaryOp::Silu, BufferUsage::Activations)
            .unwrap();
        step_ctx
            .write_tensor_data(kernel_step, &f32s_to_bytes(&kernel_values))
            .unwrap();

        let mut step_graph = Graph::new();
        step_graph
            .build_forward_expand(&step_ctx, conv_step)
            .unwrap();
        step_graph
            .build_forward_expand(&step_ctx, silu_step)
            .unwrap();

        let step_prepared = prepare_graph(&step_ctx, &step_graph, runtime.features()).unwrap();
        let step_session = MetalGraphSession::from_runtime(
            runtime,
            &step_ctx,
            &step_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let step_token_width = d_inner as usize;
        let src_row_width = src_tokens as usize;
        let mut step_conv_values = Vec::with_capacity(full_conv_values.len());
        let mut step_silu_values = Vec::with_capacity(full_silu_values.len());
        for token in 0..(n_tokens as usize) {
            let mut src_step_values = Vec::with_capacity((d_conv * d_inner * n_seqs) as usize);
            for seq in 0..(n_seqs as usize) {
                let seq_base = seq * (src_tokens as usize) * (d_inner as usize);
                for row in 0..(d_inner as usize) {
                    let row_base = seq_base + row * src_row_width;
                    src_step_values.extend_from_slice(
                        &src_full_values[row_base + token..row_base + token + d_conv as usize],
                    );
                }
            }
            let src_step_bytes = f32s_to_bytes(&src_step_values);
            let step_execution = step_session
                .execute(
                    &step_ctx,
                    &[MetalGraphTensorWrite {
                        tensor_id: src_step,
                        bytes: &src_step_bytes,
                    }],
                    &[conv_step, silu_step],
                )
                .unwrap();
            let conv_values = bytes_to_f32s(step_execution.outputs.get(&conv_step).unwrap());
            let silu_values = bytes_to_f32s(step_execution.outputs.get(&silu_step).unwrap());
            assert_eq!(conv_values.len(), step_token_width);
            assert_eq!(silu_values.len(), step_token_width);
            step_conv_values.extend_from_slice(&conv_values);
            step_silu_values.extend_from_slice(&silu_values);
        }

        assert_eq!(full_conv_values.len(), step_conv_values.len());
        for (a, e) in full_conv_values.iter().zip(step_conv_values.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "ssm_conv multi-token mismatch: actual={} expected={}",
                a,
                e
            );
        }

        assert_eq!(full_silu_values.len(), step_silu_values.len());
        for (a, e) in full_silu_values.iter().zip(step_silu_values.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "ssm_conv multi-token silu mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_concat_with_transposed_source_consistently_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let prefix_rows = 3_i64;
        let qkv_dim = 512_i64;
        let n_tokens = 2_i64;
        let n_seqs = 1_i64;

        let mut ctx = Context::new(InitParams {
            mem_size: 8 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let conv_states = ctx
            .new_tensor_3d(
                TensorType::F32,
                prefix_rows,
                qkv_dim,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let qkv = ctx
            .new_tensor_3d(
                TensorType::F32,
                qkv_dim,
                n_tokens,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let qkv_t = ctx.transpose(qkv).unwrap();
        let qkv_flat = ctx.cont_2d(qkv, qkv_dim * n_tokens, n_seqs).unwrap();
        let conv_input = ctx
            .concat(conv_states, qkv_t, 0, BufferUsage::Activations)
            .unwrap();
        let conv_input_flat = ctx
            .cont_2d(conv_input, (prefix_rows + n_tokens) * qkv_dim, n_seqs)
            .unwrap();

        let conv_states_values = vec![0.0f32; (prefix_rows * qkv_dim * n_seqs) as usize];
        let qkv_values = patterned_f32s((qkv_dim * n_tokens * n_seqs) as usize, -0.17, 0.0009);
        ctx.write_tensor_data(conv_states, &f32s_to_bytes(&conv_states_values))
            .unwrap();
        ctx.write_tensor_data(qkv, &f32s_to_bytes(&qkv_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, qkv_flat).unwrap();
        graph.build_forward_expand(&ctx, conv_input_flat).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session
            .execute(&ctx, &[], &[qkv_flat, conv_input_flat])
            .unwrap();
        let actual_qkv = bytes_to_f32s(execution.outputs.get(&qkv_flat).unwrap());
        let actual_conv_input = bytes_to_f32s(execution.outputs.get(&conv_input_flat).unwrap());

        let expected_qkv = qkv_values.clone();
        let mut expected_conv_input =
            Vec::with_capacity(((prefix_rows + n_tokens) * qkv_dim * n_seqs) as usize);
        for hidden_index in 0..(qkv_dim as usize) {
            for row in 0..(prefix_rows as usize) {
                let _ = row;
                expected_conv_input.push(0.0);
            }
            for token_index in 0..(n_tokens as usize) {
                expected_conv_input.push(qkv_values[token_index * qkv_dim as usize + hidden_index]);
            }
        }

        assert_eq!(actual_qkv.len(), expected_qkv.len());
        for (a, e) in actual_qkv.iter().zip(expected_qkv.iter()) {
            assert!(
                (a - e).abs() < 1.0e-6,
                "qkv flat mismatch: actual={} expected={}",
                a,
                e
            );
        }

        assert_eq!(actual_conv_input.len(), expected_conv_input.len());
        for (a, e) in actual_conv_input.iter().zip(expected_conv_input.iter()) {
            assert!(
                (a - e).abs() < 1.0e-6,
                "concat-transpose mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_get_rows_multi_row_consistently_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let width = 128_i64;
        let source_rows = 6_i64;
        let gather_rows = 2_i64;

        let mut ctx = Context::new(InitParams {
            mem_size: 8 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let src = ctx
            .new_tensor_2d(TensorType::F32, width, source_rows, BufferUsage::Weights)
            .unwrap();
        let rows = ctx
            .new_tensor_1d(TensorType::I32, gather_rows, BufferUsage::Activations)
            .unwrap();
        let gathered = ctx.get_rows(src, rows, BufferUsage::Activations).unwrap();
        let gathered = ctx.cont_2d(gathered, width, gather_rows).unwrap();

        let src_values = patterned_f32s((width * source_rows) as usize, -0.31, 0.002);
        let row_values = [1_i32, 4_i32];
        ctx.write_tensor_data(src, &f32s_to_bytes(&src_values))
            .unwrap();
        ctx.write_tensor_data(rows, &i32s_to_bytes(&row_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, gathered).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let execution = session.execute(&ctx, &[], &[gathered]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&gathered).unwrap());
        let expected = cpu_get_rows_f32(&src_values, width as usize, &row_values);

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-6,
                "get_rows multi-row mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_get_rows_multi_row_f16_consistently_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let width = 128_i64;
        let source_rows = 6_i64;

        let mut full_ctx = Context::new(InitParams {
            mem_size: 16 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let src_f32 = full_ctx
            .new_tensor_2d(TensorType::F32, width, source_rows, BufferUsage::Weights)
            .unwrap();
        let src = cast_tensor_to_type(&mut full_ctx, src_f32, TensorType::F16).unwrap();
        let rows_full = full_ctx
            .new_tensor_1d(TensorType::I32, 2, BufferUsage::Activations)
            .unwrap();
        let gathered_full = full_ctx
            .get_rows(src, rows_full, BufferUsage::Activations)
            .unwrap();
        let gathered_full = full_ctx.cont_2d(gathered_full, width, 2).unwrap();

        let src_values = patterned_f32s((width * source_rows) as usize, -0.27, 0.0017);
        let row_values = [1_i32, 4_i32];
        full_ctx
            .write_tensor_data(src_f32, &f32s_to_bytes(&src_values))
            .unwrap();
        full_ctx
            .write_tensor_data(rows_full, &i32s_to_bytes(&row_values))
            .unwrap();

        let mut full_graph = Graph::new();
        full_graph
            .build_forward_expand(&full_ctx, gathered_full)
            .unwrap();
        let full_prepared = prepare_graph(&full_ctx, &full_graph, runtime.features()).unwrap();
        let full_session = MetalGraphSession::from_runtime(
            runtime,
            &full_ctx,
            &full_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let full_execution = full_session
            .execute(&full_ctx, &[], &[gathered_full])
            .unwrap();
        let full_values = bytes_to_f32s(full_execution.outputs.get(&gathered_full).unwrap());

        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let mut step_ctx = Context::new(InitParams {
            mem_size: 16 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let step_src_f32 = step_ctx
            .new_tensor_2d(TensorType::F32, width, source_rows, BufferUsage::Weights)
            .unwrap();
        let step_src = cast_tensor_to_type(&mut step_ctx, step_src_f32, TensorType::F16).unwrap();
        let rows_step = step_ctx
            .new_tensor_1d(TensorType::I32, 1, BufferUsage::Activations)
            .unwrap();
        let gathered_step = step_ctx
            .get_rows(step_src, rows_step, BufferUsage::Activations)
            .unwrap();
        let gathered_step = step_ctx.cont_2d(gathered_step, width, 1).unwrap();

        step_ctx
            .write_tensor_data(step_src_f32, &f32s_to_bytes(&src_values))
            .unwrap();

        let mut step_graph = Graph::new();
        step_graph
            .build_forward_expand(&step_ctx, gathered_step)
            .unwrap();
        let step_prepared = prepare_graph(&step_ctx, &step_graph, runtime.features()).unwrap();
        let step_session = MetalGraphSession::from_runtime(
            runtime,
            &step_ctx,
            &step_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let mut step_values = Vec::with_capacity(full_values.len());
        for &row in &row_values {
            let row_bytes = i32s_to_bytes(&[row]);
            let execution = step_session
                .execute(
                    &step_ctx,
                    &[MetalGraphTensorWrite {
                        tensor_id: rows_step,
                        bytes: &row_bytes,
                    }],
                    &[gathered_step],
                )
                .unwrap();
            step_values.extend_from_slice(&bytes_to_f32s(
                execution.outputs.get(&gathered_step).unwrap(),
            ));
        }

        assert_eq!(full_values.len(), step_values.len());
        for (a, e) in full_values.iter().zip(step_values.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "get_rows multi-row f16 mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_get_rows_multi_row_q5k_consistently_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let width = 2048_i64;
        let source_rows = 6_i64;

        let mut full_ctx = Context::new(InitParams {
            mem_size: 16 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let src = full_ctx
            .new_tensor_2d(TensorType::Q5K, width, source_rows, BufferUsage::Weights)
            .unwrap();
        let rows_full = full_ctx
            .new_tensor_1d(TensorType::I32, 2, BufferUsage::Activations)
            .unwrap();
        let gathered_full_raw = full_ctx
            .get_rows(src, rows_full, BufferUsage::Activations)
            .unwrap();
        let gathered_full_cont = full_ctx.cont_2d(gathered_full_raw, width, 2).unwrap();

        let src_bytes = patterned_q5k_tensor_bytes(source_rows as usize, width as usize);
        let row_values = [1_i32, 4_i32];
        full_ctx.write_tensor_data(src, &src_bytes).unwrap();
        full_ctx
            .write_tensor_data(rows_full, &i32s_to_bytes(&row_values))
            .unwrap();

        let mut full_graph = Graph::new();
        full_graph
            .build_forward_expand(&full_ctx, gathered_full_raw)
            .unwrap();
        full_graph
            .build_forward_expand(&full_ctx, gathered_full_cont)
            .unwrap();
        let full_prepared = prepare_graph(&full_ctx, &full_graph, runtime.features()).unwrap();
        let full_session = MetalGraphSession::from_runtime(
            runtime,
            &full_ctx,
            &full_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let full_src_binding = binding(full_session.compiled(), src).unwrap();
        let full_rows_binding = binding(full_session.compiled(), rows_full).unwrap();
        let full_src_image = full_session
            .runtime()
            .read_buffer_range(
                &full_session.compiled().main_buffer,
                full_src_binding.offset_bytes,
                full_src_binding.size_bytes,
            )
            .unwrap();
        let full_rows_image = full_session
            .runtime()
            .read_buffer_range(
                &full_session.compiled().main_buffer,
                full_rows_binding.offset_bytes,
                full_rows_binding.size_bytes,
            )
            .unwrap();
        assert_eq!(full_src_image, src_bytes);
        assert_eq!(full_rows_image, i32s_to_bytes(&row_values));
        let full_execution = full_session
            .execute(&full_ctx, &[], &[gathered_full_raw, gathered_full_cont])
            .unwrap();
        let full_values = bytes_to_f32s(full_execution.outputs.get(&gathered_full_raw).unwrap());
        let full_cont_values =
            bytes_to_f32s(full_execution.outputs.get(&gathered_full_cont).unwrap());
        let expected_full = cpu_get_rows_q5k(
            &src_bytes,
            width as usize,
            source_rows as usize,
            &row_values,
        );

        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let mut step_ctx = Context::new(InitParams {
            mem_size: 16 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let step_src = step_ctx
            .new_tensor_2d(TensorType::Q5K, width, source_rows, BufferUsage::Weights)
            .unwrap();
        let rows_step = step_ctx
            .new_tensor_1d(TensorType::I32, 1, BufferUsage::Activations)
            .unwrap();
        let gathered_step_raw = step_ctx
            .get_rows(step_src, rows_step, BufferUsage::Activations)
            .unwrap();
        let gathered_step_cont = step_ctx.cont_2d(gathered_step_raw, width, 1).unwrap();

        step_ctx.write_tensor_data(step_src, &src_bytes).unwrap();

        let mut step_graph = Graph::new();
        step_graph
            .build_forward_expand(&step_ctx, gathered_step_raw)
            .unwrap();
        step_graph
            .build_forward_expand(&step_ctx, gathered_step_cont)
            .unwrap();
        let step_prepared = prepare_graph(&step_ctx, &step_graph, runtime.features()).unwrap();
        let step_session = MetalGraphSession::from_runtime(
            runtime,
            &step_ctx,
            &step_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let step_src_binding = binding(step_session.compiled(), step_src).unwrap();
        let step_src_image = step_session
            .runtime()
            .read_buffer_range(
                &step_session.compiled().main_buffer,
                step_src_binding.offset_bytes,
                step_src_binding.size_bytes,
            )
            .unwrap();
        assert_eq!(step_src_image, src_bytes);
        let mut step_raw_values = Vec::with_capacity(full_values.len());
        let mut step_cont_values = Vec::with_capacity(full_values.len());
        for &row in &row_values {
            let row_bytes = i32s_to_bytes(&[row]);
            let execution = step_session
                .execute(
                    &step_ctx,
                    &[MetalGraphTensorWrite {
                        tensor_id: rows_step,
                        bytes: &row_bytes,
                    }],
                    &[gathered_step_raw, gathered_step_cont],
                )
                .unwrap();
            step_raw_values.extend_from_slice(&bytes_to_f32s(
                execution.outputs.get(&gathered_step_raw).unwrap(),
            ));
            step_cont_values.extend_from_slice(&bytes_to_f32s(
                execution.outputs.get(&gathered_step_cont).unwrap(),
            ));
        }

        assert_eq!(full_values.len(), expected_full.len());
        assert_eq!(full_cont_values.len(), expected_full.len());
        assert_eq!(step_raw_values.len(), expected_full.len());
        assert_eq!(step_cont_values.len(), expected_full.len());
        for (a, e) in full_values.iter().zip(expected_full.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "get_rows multi-row q5k full mismatch: actual={} expected={}",
                a,
                e
            );
        }
        for (a, e) in full_cont_values.iter().zip(expected_full.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "get_rows multi-row q5k full cont mismatch: actual={} expected={}",
                a,
                e
            );
        }
        for (a, e) in step_raw_values.iter().zip(expected_full.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "get_rows multi-row q5k step mismatch: actual={} expected={}",
                a,
                e
            );
        }
        for (a, e) in step_cont_values.iter().zip(expected_full.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "get_rows multi-row q5k step cont mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_get_rows_3d_with_noncontiguous_topk_ids_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 22,
            mem_buffer: None,
            no_alloc: false,
        });

        let width = 4_i64;
        let source_rows = 16_i64;
        let tokens = 2_i64;
        let top_k = 4_i64;

        let logits = ctx
            .new_tensor_2d(
                TensorType::F32,
                source_rows,
                tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let sorted = ctx.argsort(logits, BufferUsage::Activations).unwrap();
        ctx.tensor_mut(sorted)
            .unwrap()
            .set_op_param_i32(0, SortOrder::Desc as i32);
        let sorted_tensor = ctx.tensor(sorted).unwrap().clone();
        let ids = ctx
            .view_4d(
                sorted,
                top_k,
                sorted_tensor.ne[1],
                sorted_tensor.ne[2],
                sorted_tensor.ne[3],
                sorted_tensor.nb[1],
                sorted_tensor.nb[2],
                sorted_tensor.nb[3],
                0,
            )
            .unwrap();

        let src = ctx
            .new_tensor_3d(
                TensorType::F32,
                width,
                source_rows,
                tokens,
                BufferUsage::Weights,
            )
            .unwrap();
        let gathered = ctx.get_rows(src, ids, BufferUsage::Activations).unwrap();

        let logits_values = vec![
            0.1, 0.4, 1.2, -0.3, 0.9, 0.7, -0.2, 1.1, 0.6, 0.5, 0.3, 0.2, 1.0, -0.4, 0.8, 0.0, 0.2,
            1.3, 0.7, 0.1, -0.2, 0.5, 1.1, 0.4, 0.9, 0.8, 0.6, 0.3, 0.0, -0.1, 1.2, 1.0,
        ];
        let src_values = patterned_f32s((width * source_rows * tokens) as usize, -0.21, 0.031);
        ctx.write_tensor_data(logits, &f32s_to_bytes(&logits_values))
            .unwrap();
        ctx.write_tensor_data(src, &f32s_to_bytes(&src_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, gathered).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[gathered]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&gathered).unwrap());
        let ids_values = cpu_top_k_rows_i32(&logits_values, source_rows as usize, top_k as usize);
        let expected = cpu_get_rows_3d_f32(
            &src_values,
            width as usize,
            source_rows as usize,
            tokens as usize,
            &ids_values,
            top_k as usize,
        );

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-6,
                "get_rows 3d noncontiguous ids mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_mul_mat_q5k_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let width = 2048_i64;
        let rows = 128_i64;
        let tokens = 2_i64;

        let mut ctx = Context::new(InitParams {
            mem_size: 16 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let weights = ctx
            .new_tensor_2d(TensorType::Q5K, width, rows, BufferUsage::Weights)
            .unwrap();
        let input = ctx
            .new_tensor_2d(TensorType::F32, width, tokens, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .mul_mat(weights, input, BufferUsage::Activations)
            .unwrap();

        let weight_bytes = patterned_q5k_tensor_bytes(rows as usize, width as usize);
        let input_values = patterned_f32s((width * tokens) as usize, -0.12, 0.0008);
        ctx.write_tensor_data(weights, &weight_bytes).unwrap();
        ctx.write_tensor_data(input, &f32s_to_bytes(&input_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_mul_mat_q5k_f32(
            &weight_bytes,
            &input_values,
            width as usize,
            rows as usize,
            tokens as usize,
        );

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            let tol = 1.0e-4_f32.max(e.abs() * 2.0e-6);
            assert!(
                (a - e).abs() < tol,
                "mul_mat q5k mismatch: actual={} expected={} tol={}",
                a,
                e,
                tol
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_mul_mat_f32_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let width = 2048_i64;
        let rows = 256_i64;
        let tokens = 2_i64;

        let mut ctx = Context::new(InitParams {
            mem_size: 16 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let weights = ctx
            .new_tensor_2d(TensorType::F32, width, rows, BufferUsage::Weights)
            .unwrap();
        let input = ctx
            .new_tensor_2d(TensorType::F32, width, tokens, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .mul_mat(weights, input, BufferUsage::Activations)
            .unwrap();

        let weight_values = patterned_f32s((width * rows) as usize, -0.08, 0.00005);
        let input_values = patterned_f32s((width * tokens) as usize, 0.12, -0.00007);
        ctx.write_tensor_data(weights, &f32s_to_bytes(&weight_values))
            .unwrap();
        ctx.write_tensor_data(input, &f32s_to_bytes(&input_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_mul_mat_f32(
            &weight_values,
            &input_values,
            width as usize,
            rows as usize,
            tokens as usize,
        );

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            let tol = 1.0e-4_f32.max(e.abs() * 1.0e-5);
            assert!(
                (a - e).abs() < tol,
                "mul_mat f32 mismatch: actual={} expected={} tol={}",
                a,
                e,
                tol
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_mul_mat_f32_graph_with_high_variance_values_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let width = 2048_i64;
        let rows = 256_i64;
        let tokens = 2_i64;

        let mut ctx = Context::new(InitParams {
            mem_size: 16 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let weights = ctx
            .new_tensor_2d(TensorType::F32, width, rows, BufferUsage::Weights)
            .unwrap();
        let input = ctx
            .new_tensor_2d(TensorType::F32, width, tokens, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .mul_mat(weights, input, BufferUsage::Activations)
            .unwrap();

        let weight_values = hashed_f32s((width * rows) as usize, 0x3b92dc1f, 0.45, 0.03, 0.9);
        let input_values = hashed_f32s((width * tokens) as usize, 0x91e10da5, 0.65, -0.02, 0.6);
        ctx.write_tensor_data(weights, &f32s_to_bytes(&weight_values))
            .unwrap();
        ctx.write_tensor_data(input, &f32s_to_bytes(&input_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_mul_mat_f32(
            &weight_values,
            &input_values,
            width as usize,
            rows as usize,
            tokens as usize,
        );

        assert_eq!(actual.len(), expected.len());
        for (index, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
            let tol = 2.0e-5_f32.max(e.abs() * 2.5e-6);
            let window_start = index.saturating_sub(4);
            let window_end = usize::min(index + 20, actual.len().saturating_sub(1));
            assert!(
                (a - e).abs() < tol,
                "mul_mat f32 high-variance mismatch at {}: actual={} expected={} tol={} actual_prefix={:?} expected_prefix={:?} actual_window={:?} expected_window={:?}",
                index,
                a,
                e,
                tol,
                &actual[..usize::min(8, actual.len())],
                &expected[..usize::min(8, expected.len())],
                &actual[window_start..=window_end],
                &expected[window_start..=window_end],
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_set_inplace_chunk_output_view_consistently_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let s_v = 32_i64;
        let chunk_size = 16_i64;
        let n_chunks = 1_i64;
        let h_v = 2_i64;
        let n_tokens = 2_i64;
        let n_seqs = 1_i64;

        let mut ctx = Context::new(InitParams {
            mem_size: 8 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let v_base = ctx
            .new_tensor_4d(
                TensorType::F32,
                s_v,
                chunk_size,
                n_chunks,
                h_v * n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let o_ch = ctx
            .new_tensor_4d(
                TensorType::F32,
                s_v,
                chunk_size,
                1,
                h_v * n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let v_set = {
            let v_tensor = ctx.tensor(v_base).unwrap().clone();
            ctx.set_inplace(
                v_base,
                o_ch,
                v_tensor.nb[1],
                v_tensor.nb[2],
                v_tensor.nb[3],
                0,
            )
            .unwrap()
        };
        let output = ctx
            .view_4d(
                v_set,
                s_v,
                n_tokens,
                h_v,
                n_seqs,
                ggml_row_size_for_type(TensorType::F32, s_v).unwrap(),
                ggml_row_size_for_type(TensorType::F32, s_v * chunk_size * n_chunks).unwrap(),
                ggml_row_size_for_type(TensorType::F32, s_v * chunk_size * n_chunks * h_v).unwrap(),
                0,
            )
            .unwrap();
        let output = ctx.permute(output, [0, 2, 1, 3]).unwrap();
        let output_cont = ctx.cont_2d(output, s_v * h_v, n_tokens * n_seqs).unwrap();

        let v_base_values = patterned_f32s(
            (s_v * chunk_size * n_chunks * h_v * n_seqs) as usize,
            -0.15,
            0.001,
        );
        let o_ch_values = patterned_f32s((s_v * chunk_size * h_v * n_seqs) as usize, 0.12, -0.0007);
        ctx.write_tensor_data(v_base, &f32s_to_bytes(&v_base_values))
            .unwrap();
        ctx.write_tensor_data(o_ch, &f32s_to_bytes(&o_ch_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, v_set).unwrap();
        graph.build_forward_expand(&ctx, output_cont).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let execution = session.execute(&ctx, &[], &[v_set, output_cont]).unwrap();
        let actual_v = bytes_to_f32s(execution.outputs.get(&v_set).unwrap());
        let actual_output = bytes_to_f32s(execution.outputs.get(&output_cont).unwrap());

        assert_eq!(actual_v.len(), o_ch_values.len());
        for (a, e) in actual_v.iter().zip(o_ch_values.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "set_inplace chunk value mismatch: actual={} expected={}",
                a,
                e
            );
        }

        let mut expected_output = Vec::with_capacity((s_v * h_v * n_tokens * n_seqs) as usize);
        let chunk_width = s_v as usize;
        let head_stride = (chunk_size * s_v) as usize;
        let batch_stride = (h_v * chunk_size * s_v) as usize;
        for seq in 0..(n_seqs as usize) {
            let seq_base = seq * batch_stride;
            for token in 0..(n_tokens as usize) {
                for head in 0..(h_v as usize) {
                    let head_base = seq_base + head * head_stride;
                    let token_base = head_base + token * chunk_width;
                    expected_output
                        .extend_from_slice(&o_ch_values[token_base..token_base + chunk_width]);
                }
            }
        }

        assert_eq!(actual_output.len(), expected_output.len());
        for (a, e) in actual_output.iter().zip(expected_output.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "set_inplace output view mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_solve_tri_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let n = 64_i64;
        let k = 64_i64;
        let batches = 2_i64;

        let mut ctx = Context::new(InitParams {
            mem_size: 8 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let a = ctx
            .new_tensor_4d(TensorType::F32, n, n, 1, batches, BufferUsage::Activations)
            .unwrap();
        let b = ctx
            .new_tensor_4d(TensorType::F32, k, n, 1, batches, BufferUsage::Activations)
            .unwrap();
        let out = ctx.solve_tri(a, b, BufferUsage::Activations).unwrap();

        let mut a_values = vec![0.0f32; (n * n * batches) as usize];
        for batch in 0..(batches as usize) {
            let batch_base = batch * (n * n) as usize;
            for row in 0..(n as usize) {
                for col in 0..(n as usize) {
                    let idx = batch_base + row * n as usize + col;
                    a_values[idx] = if col > row {
                        0.0
                    } else if col == row {
                        1.0 + 0.01 * row as f32
                    } else {
                        0.001 * (1 + row + col) as f32
                    };
                }
            }
        }
        let b_values = patterned_f32s((k * n * batches) as usize, -0.2, 0.0009);

        ctx.write_tensor_data(a, &f32s_to_bytes(&a_values)).unwrap();
        ctx.write_tensor_data(b, &f32s_to_bytes(&b_values)).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_solve_tri_f32(
            &a_values,
            &b_values,
            n as usize,
            k as usize,
            batches as usize,
        );

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "solve_tri output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_broadcast_mul_chunking_shapes_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let s = 64_i64;
        let cs = 64_i64;
        let h = 2_i64;

        let mut ctx = Context::new(InitParams {
            mem_size: 8 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let a_dim1 = ctx
            .new_tensor_4d(TensorType::F32, cs, s, 1, h, BufferUsage::Activations)
            .unwrap();
        let b_dim1 = ctx
            .new_tensor_4d(TensorType::F32, cs, 1, 1, h, BufferUsage::Activations)
            .unwrap();
        let out_dim1 = ctx
            .binary_like_a(Op::Mul, a_dim1, b_dim1, BufferUsage::Activations)
            .unwrap();

        let a_dim0 = ctx
            .new_tensor_4d(TensorType::F32, s, cs, 1, h, BufferUsage::Activations)
            .unwrap();
        let b_dim0 = ctx
            .new_tensor_4d(TensorType::F32, 1, cs, 1, h, BufferUsage::Activations)
            .unwrap();
        let out_dim0 = ctx
            .binary_like_a(Op::Mul, a_dim0, b_dim0, BufferUsage::Activations)
            .unwrap();

        let a_dim1_values = patterned_f32s((cs * s * h) as usize, -0.05, 0.0003);
        let b_dim1_values = patterned_f32s((cs * h) as usize, 0.9, -0.0007);
        let a_dim0_values = patterned_f32s((s * cs * h) as usize, 0.07, -0.0002);
        let b_dim0_values = patterned_f32s((cs * h) as usize, -0.4, 0.0005);

        ctx.write_tensor_data(a_dim1, &f32s_to_bytes(&a_dim1_values))
            .unwrap();
        ctx.write_tensor_data(b_dim1, &f32s_to_bytes(&b_dim1_values))
            .unwrap();
        ctx.write_tensor_data(a_dim0, &f32s_to_bytes(&a_dim0_values))
            .unwrap();
        ctx.write_tensor_data(b_dim0, &f32s_to_bytes(&b_dim0_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out_dim1).unwrap();
        graph.build_forward_expand(&ctx, out_dim0).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let execution = session.execute(&ctx, &[], &[out_dim1, out_dim0]).unwrap();
        let actual_dim1 = bytes_to_f32s(execution.outputs.get(&out_dim1).unwrap());
        let actual_dim0 = bytes_to_f32s(execution.outputs.get(&out_dim0).unwrap());
        let expected_dim1 = cpu_broadcast_mul_dim1(
            &a_dim1_values,
            &b_dim1_values,
            cs as usize,
            s as usize,
            h as usize,
        );
        let expected_dim0 = cpu_broadcast_mul_dim0(
            &a_dim0_values,
            &b_dim0_values,
            s as usize,
            cs as usize,
            h as usize,
        );

        assert_eq!(actual_dim1.len(), expected_dim1.len());
        for (a, e) in actual_dim1.iter().zip(expected_dim1.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "broadcast mul dim1 mismatch: actual={} expected={}",
                a,
                e
            );
        }

        assert_eq!(actual_dim0.len(), expected_dim0.len());
        for (a, e) in actual_dim0.iter().zip(expected_dim0.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "broadcast mul dim0 mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_flash_attn_vec_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let d = 128_i64;
        let n_q = 1_i64;
        let n_kv = 3_i64;

        let q = ctx
            .new_tensor_4d(TensorType::F32, d, n_q, 1, 1, BufferUsage::Activations)
            .unwrap();
        let k = ctx
            .new_tensor_4d(TensorType::F32, d, n_kv, 1, 1, BufferUsage::Activations)
            .unwrap();
        let v = ctx
            .new_tensor_4d(TensorType::F32, d, n_kv, 1, 1, BufferUsage::Activations)
            .unwrap();
        let attn = ctx
            .flash_attn_ext(
                q,
                k,
                v,
                None,
                1.0 / (d as f32).sqrt(),
                0.0,
                0.0,
                BufferUsage::Activations,
            )
            .unwrap();

        let q_values = patterned_f32s(d as usize, 0.1, 0.01);
        let k_values = patterned_f32s((d * n_kv) as usize, -0.05, 0.02);
        let v_values = patterned_f32s((d * n_kv) as usize, 0.2, -0.015);
        ctx.write_tensor_data(q, &f32s_to_bytes(&q_values)).unwrap();
        ctx.write_tensor_data(k, &f32s_to_bytes(&k_values)).unwrap();
        ctx.write_tensor_data(v, &f32s_to_bytes(&v_values)).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, attn).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[attn]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&attn).unwrap());
        let expected = cpu_flash_attn_f32(
            &q_values,
            &k_values,
            &v_values,
            d as usize,
            n_q as usize,
            n_kv as usize,
        );

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 2.0e-3,
                "flash_attn output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_flash_attn_vec_from_strided_cache_view_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let d = 32_i64;
        let n_q = 1_i64;
        let n_kv = 2_i64;

        let q = ctx
            .new_tensor_4d(TensorType::F32, d, n_q, 1, 1, BufferUsage::Activations)
            .unwrap();
        let k_cache = ctx
            .new_tensor_3d(TensorType::F32, d, n_kv, 1, BufferUsage::State)
            .unwrap();
        let v_cache = ctx
            .new_tensor_3d(TensorType::F32, d, n_kv, 1, BufferUsage::State)
            .unwrap();
        let k_cur = ctx
            .new_tensor_2d(TensorType::F32, d, 1, BufferUsage::Activations)
            .unwrap();
        let v_cur = ctx
            .new_tensor_2d(TensorType::F32, d, 1, BufferUsage::Activations)
            .unwrap();
        let rows = ctx
            .new_tensor_1d(TensorType::I32, 1, BufferUsage::Activations)
            .unwrap();

        let k_written = ctx
            .set_rows(k_cache, k_cur, rows, BufferUsage::State)
            .unwrap();
        let v_written = ctx
            .set_rows(v_cache, v_cur, rows, BufferUsage::State)
            .unwrap();

        let k_view = ctx
            .view_4d(
                k_written,
                d,
                n_kv,
                1,
                1,
                ggml_row_size_for_type(TensorType::F32, d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d * n_kv).unwrap(),
                0,
            )
            .unwrap();
        let v_view = ctx
            .view_4d(
                v_written,
                d,
                n_kv,
                1,
                1,
                ggml_row_size_for_type(TensorType::F32, d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d * n_kv).unwrap(),
                0,
            )
            .unwrap();
        let attn = ctx
            .flash_attn_ext(
                q,
                k_view,
                v_view,
                None,
                1.0 / (d as f32).sqrt(),
                0.0,
                0.0,
                BufferUsage::Activations,
            )
            .unwrap();

        let q_values = patterned_f32s(d as usize, 0.25, -0.01);
        let k0_values = patterned_f32s(d as usize, -0.15, 0.02);
        let k1_values = patterned_f32s(d as usize, 0.35, -0.015);
        let v0_values = patterned_f32s(d as usize, 0.05, 0.03);
        let v1_values = patterned_f32s(d as usize, -0.2, 0.01);

        let mut k_cache_values = vec![0.0f32; (d * n_kv) as usize];
        let mut v_cache_values = vec![0.0f32; (d * n_kv) as usize];
        k_cache_values[..d as usize].copy_from_slice(&k0_values);
        v_cache_values[..d as usize].copy_from_slice(&v0_values);

        ctx.write_tensor_data(q, &f32s_to_bytes(&q_values)).unwrap();
        ctx.write_tensor_data(k_cache, &f32s_to_bytes(&k_cache_values))
            .unwrap();
        ctx.write_tensor_data(v_cache, &f32s_to_bytes(&v_cache_values))
            .unwrap();
        ctx.write_tensor_data(k_cur, &f32s_to_bytes(&k1_values))
            .unwrap();
        ctx.write_tensor_data(v_cur, &f32s_to_bytes(&v1_values))
            .unwrap();
        ctx.write_tensor_data(rows, &i32s_to_bytes(&[1])).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, attn).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[attn]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&attn).unwrap());
        let mut expected_k = k0_values.clone();
        expected_k.extend_from_slice(&k1_values);
        let mut expected_v = v0_values.clone();
        expected_v.extend_from_slice(&v1_values);
        let expected = cpu_flash_attn_f32(
            &q_values,
            &expected_k,
            &expected_v,
            d as usize,
            1,
            n_kv as usize,
        );

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 2.0e-3,
                "flash_attn strided cache output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_flash_attn_vec_from_strided_gqa_cache_view_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut full_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let d = 32_i64;
        let n_q = 2_i64;
        let n_head = 4_i64;
        let n_kv = 2_i64;
        let n_kv_head = 2_i64;

        let q_base = full_ctx
            .new_tensor_4d(TensorType::F32, d, n_head, n_q, 1, BufferUsage::Activations)
            .unwrap();
        let k_base = full_ctx
            .new_tensor_4d(
                TensorType::F32,
                d,
                n_kv_head,
                n_kv,
                1,
                BufferUsage::Activations,
            )
            .unwrap();
        let v_base = full_ctx
            .new_tensor_4d(
                TensorType::F32,
                d,
                n_kv_head,
                n_kv,
                1,
                BufferUsage::Activations,
            )
            .unwrap();
        let q_full = full_ctx.permute(q_base, [0, 2, 1, 3]).unwrap();
        let k_full = full_ctx.permute(k_base, [0, 2, 1, 3]).unwrap();
        let v_full = full_ctx.permute(v_base, [0, 2, 1, 3]).unwrap();
        let full_attn = full_ctx
            .flash_attn_ext(
                q_full,
                k_full,
                v_full,
                None,
                1.0 / (d as f32).sqrt(),
                0.0,
                0.0,
                BufferUsage::Activations,
            )
            .unwrap();

        let q_base_values = patterned_f32s((d * n_q * n_head) as usize, -0.2, 0.004);
        let k_base_values = patterned_f32s((d * n_kv * n_kv_head) as usize, 0.15, -0.006);
        let v_base_values = patterned_f32s((d * n_kv * n_kv_head) as usize, -0.05, 0.008);

        full_ctx
            .write_tensor_data(q_base, &f32s_to_bytes(&q_base_values))
            .unwrap();
        full_ctx
            .write_tensor_data(k_base, &f32s_to_bytes(&k_base_values))
            .unwrap();
        full_ctx
            .write_tensor_data(v_base, &f32s_to_bytes(&v_base_values))
            .unwrap();

        let mut full_graph = Graph::new();
        full_graph
            .build_forward_expand(&full_ctx, full_attn)
            .unwrap();

        let full_prepared = prepare_graph(&full_ctx, &full_graph, runtime.features()).unwrap();
        let full_session = MetalGraphSession::from_runtime(
            runtime,
            &full_ctx,
            &full_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let full_execution = full_session.execute(&full_ctx, &[], &[full_attn]).unwrap();
        let full_values = bytes_to_f32s(full_execution.outputs.get(&full_attn).unwrap());
        let last_token_width = (d * n_head) as usize;
        let full_last_token = full_values[full_values.len() - last_token_width..].to_vec();

        let mut decode_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let q_step = decode_ctx
            .new_tensor_4d(TensorType::F32, d, 1, n_head, 1, BufferUsage::Activations)
            .unwrap();
        let k_cache = decode_ctx
            .new_tensor_3d(TensorType::F32, d * n_kv_head, n_kv, 1, BufferUsage::State)
            .unwrap();
        let v_cache = decode_ctx
            .new_tensor_3d(TensorType::F32, d * n_kv_head, n_kv, 1, BufferUsage::State)
            .unwrap();
        let k_cur = decode_ctx
            .new_tensor_2d(TensorType::F32, d * n_kv_head, 1, BufferUsage::Activations)
            .unwrap();
        let v_cur = decode_ctx
            .new_tensor_2d(TensorType::F32, d * n_kv_head, 1, BufferUsage::Activations)
            .unwrap();
        let rows = decode_ctx
            .new_tensor_1d(TensorType::I32, 1, BufferUsage::Activations)
            .unwrap();

        let k_written = decode_ctx
            .set_rows(k_cache, k_cur, rows, BufferUsage::State)
            .unwrap();
        let v_written = decode_ctx
            .set_rows(v_cache, v_cur, rows, BufferUsage::State)
            .unwrap();
        let k_view = decode_ctx
            .view_4d(
                k_written,
                d,
                n_kv,
                n_kv_head,
                1,
                ggml_row_size_for_type(TensorType::F32, d * n_kv_head).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d * n_kv_head * n_kv).unwrap(),
                0,
            )
            .unwrap();
        let v_view = decode_ctx
            .view_4d(
                v_written,
                d,
                n_kv,
                n_kv_head,
                1,
                ggml_row_size_for_type(TensorType::F32, d * n_kv_head).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d * n_kv_head * n_kv).unwrap(),
                0,
            )
            .unwrap();
        let decode_attn = decode_ctx
            .flash_attn_ext(
                q_step,
                k_view,
                v_view,
                None,
                1.0 / (d as f32).sqrt(),
                0.0,
                0.0,
                BufferUsage::Activations,
            )
            .unwrap();

        let q_step_values = {
            let mut values = Vec::with_capacity(last_token_width);
            for head in 0..(n_head as usize) {
                let base_offset = (d as usize) * (n_head as usize) + head * (d as usize);
                values.extend_from_slice(&q_base_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let token0_k = {
            let mut values = Vec::with_capacity((d * n_kv_head) as usize);
            for head in 0..(n_kv_head as usize) {
                let base_offset = head * (d as usize);
                values.extend_from_slice(&k_base_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let token1_k = {
            let mut values = Vec::with_capacity((d * n_kv_head) as usize);
            for head in 0..(n_kv_head as usize) {
                let base_offset = (d as usize) * (n_kv_head as usize) + head * (d as usize);
                values.extend_from_slice(&k_base_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let token0_v = {
            let mut values = Vec::with_capacity((d * n_kv_head) as usize);
            for head in 0..(n_kv_head as usize) {
                let base_offset = head * (d as usize);
                values.extend_from_slice(&v_base_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let token1_v = {
            let mut values = Vec::with_capacity((d * n_kv_head) as usize);
            for head in 0..(n_kv_head as usize) {
                let base_offset = (d as usize) * (n_kv_head as usize) + head * (d as usize);
                values.extend_from_slice(&v_base_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let mut k_cache_values = vec![0.0f32; (d * n_kv_head * n_kv) as usize];
        let mut v_cache_values = vec![0.0f32; (d * n_kv_head * n_kv) as usize];
        k_cache_values[..token0_k.len()].copy_from_slice(&token0_k);
        v_cache_values[..token0_v.len()].copy_from_slice(&token0_v);

        decode_ctx
            .write_tensor_data(q_step, &f32s_to_bytes(&q_step_values))
            .unwrap();
        decode_ctx
            .write_tensor_data(k_cache, &f32s_to_bytes(&k_cache_values))
            .unwrap();
        decode_ctx
            .write_tensor_data(v_cache, &f32s_to_bytes(&v_cache_values))
            .unwrap();
        decode_ctx
            .write_tensor_data(k_cur, &f32s_to_bytes(&token1_k))
            .unwrap();
        decode_ctx
            .write_tensor_data(v_cur, &f32s_to_bytes(&token1_v))
            .unwrap();
        decode_ctx
            .write_tensor_data(rows, &i32s_to_bytes(&[1]))
            .unwrap();

        let mut decode_graph = Graph::new();
        decode_graph
            .build_forward_expand(&decode_ctx, decode_attn)
            .unwrap();

        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let decode_prepared =
            prepare_graph(&decode_ctx, &decode_graph, runtime.features()).unwrap();
        let decode_session = MetalGraphSession::from_runtime(
            runtime,
            &decode_ctx,
            &decode_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let decode_execution = decode_session
            .execute(&decode_ctx, &[], &[decode_attn])
            .unwrap();
        let decode_values = bytes_to_f32s(decode_execution.outputs.get(&decode_attn).unwrap());

        assert_eq!(decode_values.len(), full_last_token.len());
        for (a, e) in decode_values.iter().zip(full_last_token.iter()) {
            assert!(
                (a - e).abs() < 2.0e-3,
                "flash_attn GQA cache output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_flash_attn_vec_with_causal_mask_matches_last_token_decode() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut full_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let d = 32_i64;
        let n_q = 2_i64;
        let n_head = 4_i64;
        let n_kv = 2_i64;
        let n_kv_head = 2_i64;

        let q_base = full_ctx
            .new_tensor_4d(TensorType::F32, d, n_head, n_q, 1, BufferUsage::Activations)
            .unwrap();
        let k_base = full_ctx
            .new_tensor_4d(
                TensorType::F32,
                d,
                n_kv_head,
                n_kv,
                1,
                BufferUsage::Activations,
            )
            .unwrap();
        let v_base = full_ctx
            .new_tensor_4d(
                TensorType::F32,
                d,
                n_kv_head,
                n_kv,
                1,
                BufferUsage::Activations,
            )
            .unwrap();
        let mask = full_ctx
            .new_tensor_4d(TensorType::F16, n_kv, n_q, 1, 1, BufferUsage::Activations)
            .unwrap();
        let q_full = full_ctx.permute(q_base, [0, 2, 1, 3]).unwrap();
        let k_full = full_ctx.permute(k_base, [0, 2, 1, 3]).unwrap();
        let v_full = full_ctx.permute(v_base, [0, 2, 1, 3]).unwrap();
        let full_attn = full_ctx
            .flash_attn_ext(
                q_full,
                k_full,
                v_full,
                Some(mask),
                1.0 / (d as f32).sqrt(),
                0.0,
                0.0,
                BufferUsage::Activations,
            )
            .unwrap();

        let q_base_values = patterned_f32s((d * n_q * n_head) as usize, -0.2, 0.004);
        let k_base_values = patterned_f32s((d * n_kv * n_kv_head) as usize, 0.15, -0.006);
        let v_base_values = patterned_f32s((d * n_kv * n_kv_head) as usize, -0.05, 0.008);
        let neg_inf = f32_to_f16(f32::NEG_INFINITY);
        let zero = f32_to_f16(0.0);
        let mask_values = [zero, neg_inf, zero, zero];
        let mask_bytes = mask_values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect::<Vec<_>>();

        full_ctx
            .write_tensor_data(q_base, &f32s_to_bytes(&q_base_values))
            .unwrap();
        full_ctx
            .write_tensor_data(k_base, &f32s_to_bytes(&k_base_values))
            .unwrap();
        full_ctx
            .write_tensor_data(v_base, &f32s_to_bytes(&v_base_values))
            .unwrap();
        full_ctx.write_tensor_data(mask, &mask_bytes).unwrap();

        let mut full_graph = Graph::new();
        full_graph
            .build_forward_expand(&full_ctx, full_attn)
            .unwrap();

        let full_prepared = prepare_graph(&full_ctx, &full_graph, runtime.features()).unwrap();
        let full_session = MetalGraphSession::from_runtime(
            runtime,
            &full_ctx,
            &full_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let full_execution = full_session.execute(&full_ctx, &[], &[full_attn]).unwrap();
        let full_values = bytes_to_f32s(full_execution.outputs.get(&full_attn).unwrap());
        let last_token_width = (d * n_head) as usize;
        let full_last_token = full_values[full_values.len() - last_token_width..].to_vec();

        let mut decode_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let q_step = decode_ctx
            .new_tensor_4d(TensorType::F32, d, 1, n_head, 1, BufferUsage::Activations)
            .unwrap();
        let k_cache = decode_ctx
            .new_tensor_3d(TensorType::F32, d * n_kv_head, n_kv, 1, BufferUsage::State)
            .unwrap();
        let v_cache = decode_ctx
            .new_tensor_3d(TensorType::F32, d * n_kv_head, n_kv, 1, BufferUsage::State)
            .unwrap();
        let k_cur = decode_ctx
            .new_tensor_2d(TensorType::F32, d * n_kv_head, 1, BufferUsage::Activations)
            .unwrap();
        let v_cur = decode_ctx
            .new_tensor_2d(TensorType::F32, d * n_kv_head, 1, BufferUsage::Activations)
            .unwrap();
        let rows = decode_ctx
            .new_tensor_1d(TensorType::I32, 1, BufferUsage::Activations)
            .unwrap();

        let k_written = decode_ctx
            .set_rows(k_cache, k_cur, rows, BufferUsage::State)
            .unwrap();
        let v_written = decode_ctx
            .set_rows(v_cache, v_cur, rows, BufferUsage::State)
            .unwrap();
        let k_view = decode_ctx
            .view_4d(
                k_written,
                d,
                n_kv,
                n_kv_head,
                1,
                ggml_row_size_for_type(TensorType::F32, d * n_kv_head).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d * n_kv_head * n_kv).unwrap(),
                0,
            )
            .unwrap();
        let v_view = decode_ctx
            .view_4d(
                v_written,
                d,
                n_kv,
                n_kv_head,
                1,
                ggml_row_size_for_type(TensorType::F32, d * n_kv_head).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d).unwrap(),
                ggml_row_size_for_type(TensorType::F32, d * n_kv_head * n_kv).unwrap(),
                0,
            )
            .unwrap();
        let decode_attn = decode_ctx
            .flash_attn_ext(
                q_step,
                k_view,
                v_view,
                None,
                1.0 / (d as f32).sqrt(),
                0.0,
                0.0,
                BufferUsage::Activations,
            )
            .unwrap();

        let q_step_values = {
            let mut values = Vec::with_capacity(last_token_width);
            for head in 0..(n_head as usize) {
                let base_offset = (d as usize) * (n_head as usize) + head * (d as usize);
                values.extend_from_slice(&q_base_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let token0_k = {
            let mut values = Vec::with_capacity((d * n_kv_head) as usize);
            for head in 0..(n_kv_head as usize) {
                let base_offset = head * (d as usize);
                values.extend_from_slice(&k_base_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let token1_k = {
            let mut values = Vec::with_capacity((d * n_kv_head) as usize);
            for head in 0..(n_kv_head as usize) {
                let base_offset = (d as usize) * (n_kv_head as usize) + head * (d as usize);
                values.extend_from_slice(&k_base_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let token0_v = {
            let mut values = Vec::with_capacity((d * n_kv_head) as usize);
            for head in 0..(n_kv_head as usize) {
                let base_offset = head * (d as usize);
                values.extend_from_slice(&v_base_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let token1_v = {
            let mut values = Vec::with_capacity((d * n_kv_head) as usize);
            for head in 0..(n_kv_head as usize) {
                let base_offset = (d as usize) * (n_kv_head as usize) + head * (d as usize);
                values.extend_from_slice(&v_base_values[base_offset..base_offset + d as usize]);
            }
            values
        };
        let mut k_cache_values = vec![0.0f32; (d * n_kv_head * n_kv) as usize];
        let mut v_cache_values = vec![0.0f32; (d * n_kv_head * n_kv) as usize];
        k_cache_values[..token0_k.len()].copy_from_slice(&token0_k);
        v_cache_values[..token0_v.len()].copy_from_slice(&token0_v);

        decode_ctx
            .write_tensor_data(q_step, &f32s_to_bytes(&q_step_values))
            .unwrap();
        decode_ctx
            .write_tensor_data(k_cache, &f32s_to_bytes(&k_cache_values))
            .unwrap();
        decode_ctx
            .write_tensor_data(v_cache, &f32s_to_bytes(&v_cache_values))
            .unwrap();
        decode_ctx
            .write_tensor_data(k_cur, &f32s_to_bytes(&token1_k))
            .unwrap();
        decode_ctx
            .write_tensor_data(v_cur, &f32s_to_bytes(&token1_v))
            .unwrap();
        decode_ctx
            .write_tensor_data(rows, &i32s_to_bytes(&[1]))
            .unwrap();

        let mut decode_graph = Graph::new();
        decode_graph
            .build_forward_expand(&decode_ctx, decode_attn)
            .unwrap();

        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let decode_prepared =
            prepare_graph(&decode_ctx, &decode_graph, runtime.features()).unwrap();
        let decode_session = MetalGraphSession::from_runtime(
            runtime,
            &decode_ctx,
            &decode_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let decode_execution = decode_session
            .execute(&decode_ctx, &[], &[decode_attn])
            .unwrap();
        let decode_values = bytes_to_f32s(decode_execution.outputs.get(&decode_attn).unwrap());

        assert_eq!(decode_values.len(), full_last_token.len());
        for (a, e) in decode_values.iter().zip(full_last_token.iter()) {
            assert!(
                (a - e).abs() < 2.0e-3,
                "masked flash_attn GQA output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_set_rows_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let dst = ctx
            .new_tensor_2d(TensorType::F32, 4, 4, BufferUsage::State)
            .unwrap();
        let src = ctx
            .new_tensor_2d(TensorType::F32, 4, 2, BufferUsage::Activations)
            .unwrap();
        let rows = ctx
            .new_tensor_1d(TensorType::I32, 2, BufferUsage::Activations)
            .unwrap();
        let out = ctx.set_rows(dst, src, rows, BufferUsage::State).unwrap();

        ctx.write_tensor_data(dst, &f32s_to_bytes(&[0.0f32; 16]))
            .unwrap();
        ctx.write_tensor_data(
            src,
            &f32s_to_bytes(&[
                1.0, 2.0, 3.0, 4.0, //
                5.0, 6.0, 7.0, 8.0,
            ]),
        )
        .unwrap();
        ctx.write_tensor_data(rows, &i32s_to_bytes(&[1, 3]))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        assert_eq!(
            actual,
            vec![
                0.0, 0.0, 0.0, 0.0, //
                1.0, 2.0, 3.0, 4.0, //
                0.0, 0.0, 0.0, 0.0, //
                5.0, 6.0, 7.0, 8.0,
            ]
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_add_sigmoid_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let a = ctx
            .new_tensor_2d(TensorType::F32, 8, 2, BufferUsage::Activations)
            .unwrap();
        let b = ctx
            .new_tensor_2d(TensorType::F32, 8, 2, BufferUsage::Activations)
            .unwrap();
        let add = ctx
            .binary_like_a(Op::Add, a, b, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .unary(add, crate::op::UnaryOp::Sigmoid, BufferUsage::Activations)
            .unwrap();

        let a_values = patterned_f32s(16, -0.3, 0.07);
        let b_values = patterned_f32s(16, 0.15, -0.05);
        ctx.write_tensor_data(a, &f32s_to_bytes(&a_values)).unwrap();
        ctx.write_tensor_data(b, &f32s_to_bytes(&b_values)).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = a_values
            .iter()
            .zip(b_values.iter())
            .map(|(a, b)| 1.0f32 / (1.0 + (-(a + b)).exp()))
            .collect::<Vec<_>>();

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "add+sigmoid output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_swiglu_split_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let gate = ctx
            .new_tensor_2d(TensorType::F32, 8, 2, BufferUsage::Activations)
            .unwrap();
        let up = ctx
            .new_tensor_2d(TensorType::F32, 8, 2, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .glu_split(gate, up, GluOp::Swiglu, BufferUsage::Activations)
            .unwrap();
        let gate_values = vec![
            -2.0, -0.5, 0.0, 0.5, 1.0, 1.5, -1.2, 2.0, 0.3, -1.1, 2.2, -0.7, 1.8, -2.4, 0.9, 0.4,
        ];
        let up_values = vec![
            1.0, -0.3, 0.8, 1.1, -1.4, 0.2, 2.0, -0.6, -0.7, 1.3, -1.5, 0.4, 0.9, -0.8, 1.7, -2.1,
        ];
        ctx.write_tensor_data(gate, &f32s_to_bytes(&gate_values))
            .unwrap();
        ctx.write_tensor_data(up, &f32s_to_bytes(&up_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = gate_values
            .iter()
            .zip(up_values.iter())
            .map(|(gate, up)| (gate / (1.0f32 + (-gate).exp())) * up)
            .collect::<Vec<_>>();

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "swiglu split output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_swiglu_split_single_token_consistently_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let width = 128_i64;
        let n_tokens = 2_i64;
        let token_width = width as usize;

        let mut full_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let gate_full = full_ctx
            .new_tensor_2d(TensorType::F32, width, n_tokens, BufferUsage::Activations)
            .unwrap();
        let up_full = full_ctx
            .new_tensor_2d(TensorType::F32, width, n_tokens, BufferUsage::Activations)
            .unwrap();
        let out_full = full_ctx
            .glu_split(gate_full, up_full, GluOp::Swiglu, BufferUsage::Activations)
            .unwrap();

        let gate_full_values = patterned_f32s((width * n_tokens) as usize, -1.2, 0.013);
        let up_full_values = patterned_f32s((width * n_tokens) as usize, 0.7, -0.009);
        full_ctx
            .write_tensor_data(gate_full, &f32s_to_bytes(&gate_full_values))
            .unwrap();
        full_ctx
            .write_tensor_data(up_full, &f32s_to_bytes(&up_full_values))
            .unwrap();

        let mut full_graph = Graph::new();
        full_graph
            .build_forward_expand(&full_ctx, out_full)
            .unwrap();
        let full_prepared = prepare_graph(&full_ctx, &full_graph, runtime.features()).unwrap();
        let full_session = MetalGraphSession::from_runtime(
            runtime,
            &full_ctx,
            &full_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let full_execution = full_session.execute(&full_ctx, &[], &[out_full]).unwrap();
        let full_values = bytes_to_f32s(full_execution.outputs.get(&out_full).unwrap());
        let full_last_token = full_values[full_values.len() - token_width..].to_vec();

        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let mut step_ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let gate_step = step_ctx
            .new_tensor_2d(TensorType::F32, width, 1, BufferUsage::Activations)
            .unwrap();
        let up_step = step_ctx
            .new_tensor_2d(TensorType::F32, width, 1, BufferUsage::Activations)
            .unwrap();
        let out_step = step_ctx
            .glu_split(gate_step, up_step, GluOp::Swiglu, BufferUsage::Activations)
            .unwrap();

        let gate_step_values = gate_full_values[token_width..].to_vec();
        let up_step_values = up_full_values[token_width..].to_vec();
        step_ctx
            .write_tensor_data(gate_step, &f32s_to_bytes(&gate_step_values))
            .unwrap();
        step_ctx
            .write_tensor_data(up_step, &f32s_to_bytes(&up_step_values))
            .unwrap();

        let mut step_graph = Graph::new();
        step_graph
            .build_forward_expand(&step_ctx, out_step)
            .unwrap();
        let step_prepared = prepare_graph(&step_ctx, &step_graph, runtime.features()).unwrap();
        let step_session = MetalGraphSession::from_runtime(
            runtime,
            &step_ctx,
            &step_prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();
        let step_execution = step_session.execute(&step_ctx, &[], &[out_step]).unwrap();
        let step_values = bytes_to_f32s(step_execution.outputs.get(&out_step).unwrap());

        assert_eq!(step_values.len(), full_last_token.len());
        for (a, e) in step_values.iter().zip(full_last_token.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "swiglu split token1 mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_softmax_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_2d(TensorType::F32, 6, 2, BufferUsage::Activations)
            .unwrap();
        let out = ctx.soft_max(src, BufferUsage::Activations).unwrap();
        let values = vec![
            0.2, -0.1, 0.8, -0.7, 0.3, 0.5, //
            -0.4, 1.2, 0.6, -0.2, 0.9, -1.0,
        ];
        ctx.write_tensor_data(src, &f32s_to_bytes(&values)).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_softmax_rows_f32(&values, 6);

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "softmax output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_sum_rows_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_2d(TensorType::F32, 6, 3, BufferUsage::Activations)
            .unwrap();
        let out = ctx.sum_rows(src, BufferUsage::Activations).unwrap();
        let values = vec![
            0.2, -0.1, 0.8, -0.7, 0.3, 0.5, //
            -0.4, 1.2, 0.6, -0.2, 0.9, -1.0, //
            1.0, 0.5, -0.3, 0.4, -0.6, 0.7,
        ];
        ctx.write_tensor_data(src, &f32s_to_bytes(&values)).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_sum_rows_f32(&values, 6);

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "sum_rows output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_top_k_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_2d(TensorType::F32, 8, 2, BufferUsage::Activations)
            .unwrap();
        let out = ctx.top_k(src, 3, BufferUsage::Activations).unwrap();
        let values = vec![
            0.1, 0.6, -0.4, 1.5, 0.9, 0.2, -0.7, 0.8, //
            1.1, -0.5, 0.4, 0.7, 0.3, 1.6, -0.2, 0.0,
        ];
        ctx.write_tensor_data(src, &f32s_to_bytes(&values)).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_i32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_top_k_rows_i32(&values, 8, 3);
        assert_eq!(actual, expected);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_argsort_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_2d(TensorType::F32, 8, 2, BufferUsage::Activations)
            .unwrap();
        let out = ctx.argsort(src, BufferUsage::Activations).unwrap();
        let values = vec![
            0.1, 0.6, -0.4, 1.5, 0.9, 0.2, -0.7, 0.8, //
            1.1, -0.5, 0.4, 0.7, 0.3, 1.6, -0.2, 0.0,
        ];
        ctx.write_tensor_data(src, &f32s_to_bytes(&values)).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_i32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_argsort_rows_i32(&values, 8);
        assert_eq!(actual, expected);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_add_id_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let src0 = ctx
            .new_tensor_3d(TensorType::F32, 4, 2, 2, BufferUsage::Activations)
            .unwrap();
        let bias = ctx
            .new_tensor_2d(TensorType::F32, 4, 4, BufferUsage::Weights)
            .unwrap();
        let ids = ctx
            .new_tensor_2d(TensorType::I32, 2, 2, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .add_id(src0, bias, ids, BufferUsage::Activations)
            .unwrap();

        let src0_values = vec![
            0.5, 0.7, 0.9, 1.1, //
            1.5, 1.7, 1.9, 2.1, //
            -0.5, -0.7, -0.9, -1.1, //
            -1.5, -1.7, -1.9, -2.1,
        ];
        let bias_values = vec![
            0.1, 0.2, 0.3, 0.4, //
            1.0, 1.1, 1.2, 1.3, //
            2.0, 2.1, 2.2, 2.3, //
            3.0, 3.1, 3.2, 3.3,
        ];
        let ids_values = vec![2, 1, 0, 3];
        ctx.write_tensor_data(src0, &f32s_to_bytes(&src0_values))
            .unwrap();
        ctx.write_tensor_data(bias, &f32s_to_bytes(&bias_values))
            .unwrap();
        ctx.write_tensor_data(ids, &i32s_to_bytes(&ids_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_add_id_f32(&src0_values, &bias_values, &ids_values, 4, 2, 2, 4);

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "add_id output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_mul_mat_id_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 22,
            mem_buffer: None,
            no_alloc: false,
        });

        let experts = ctx
            .new_tensor_3d(TensorType::F32, 4, 3, 4, BufferUsage::Weights)
            .unwrap();
        let input = ctx
            .new_tensor_3d(TensorType::F32, 4, 1, 2, BufferUsage::Activations)
            .unwrap();
        let ids = ctx
            .new_tensor_2d(TensorType::I32, 2, 2, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .mul_mat_id(experts, input, ids, BufferUsage::Activations)
            .unwrap();

        let expert_values = patterned_f32s(4 * 3 * 4, -0.3, 0.05);
        let input_values = vec![
            0.2, -0.1, 0.4, 0.8, //
            -0.3, 0.5, -0.6, 0.7,
        ];
        let ids_values = vec![1, 3, 0, 2];
        ctx.write_tensor_data(experts, &f32s_to_bytes(&expert_values))
            .unwrap();
        ctx.write_tensor_data(input, &f32s_to_bytes(&input_values))
            .unwrap();
        ctx.write_tensor_data(ids, &i32s_to_bytes(&ids_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected =
            cpu_mul_mat_id_f32(&expert_values, &input_values, &ids_values, 4, 3, 4, 2, 2);

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "mul_mat_id output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_mul_mat_id_with_noncontiguous_topk_ids_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 22,
            mem_buffer: None,
            no_alloc: false,
        });

        let expert_count = 16_i64;
        let used_experts = 4_i64;
        let in_dim = 4_i64;
        let out_dim = 3_i64;
        let tokens = 2_i64;

        let logits = ctx
            .new_tensor_2d(
                TensorType::F32,
                expert_count,
                tokens,
                BufferUsage::Activations,
            )
            .unwrap();
        let sorted = ctx.argsort(logits, BufferUsage::Activations).unwrap();
        ctx.tensor_mut(sorted)
            .unwrap()
            .set_op_param_i32(0, SortOrder::Desc as i32);
        let sorted_tensor = ctx.tensor(sorted).unwrap().clone();
        let ids = ctx
            .view_4d(
                sorted,
                used_experts,
                sorted_tensor.ne[1],
                sorted_tensor.ne[2],
                sorted_tensor.ne[3],
                sorted_tensor.nb[1],
                sorted_tensor.nb[2],
                sorted_tensor.nb[3],
                0,
            )
            .unwrap();

        let experts = ctx
            .new_tensor_3d(
                TensorType::F32,
                in_dim,
                out_dim,
                expert_count,
                BufferUsage::Weights,
            )
            .unwrap();
        let input = ctx
            .new_tensor_3d(TensorType::F32, in_dim, 1, tokens, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .mul_mat_id(experts, input, ids, BufferUsage::Activations)
            .unwrap();

        let logits_values = vec![
            0.1, 0.4, 1.2, -0.3, 0.9, 0.7, -0.2, 1.1, 0.6, 0.5, 0.3, 0.2, 1.0, -0.4, 0.8, 0.0, 0.2,
            1.3, 0.7, 0.1, -0.2, 0.5, 1.1, 0.4, 0.9, 0.8, 0.6, 0.3, 0.0, -0.1, 1.2, 1.0,
        ];
        let expert_values = patterned_f32s((in_dim * out_dim * expert_count) as usize, -0.3, 0.05);
        let input_values = vec![
            0.2, -0.1, 0.4, 0.8, //
            -0.3, 0.5, -0.6, 0.7,
        ];
        ctx.write_tensor_data(logits, &f32s_to_bytes(&logits_values))
            .unwrap();
        ctx.write_tensor_data(experts, &f32s_to_bytes(&expert_values))
            .unwrap();
        ctx.write_tensor_data(input, &f32s_to_bytes(&input_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let ids_values =
            cpu_top_k_rows_i32(&logits_values, expert_count as usize, used_experts as usize);
        let expected = cpu_mul_mat_id_f32(
            &expert_values,
            &input_values,
            &ids_values,
            in_dim as usize,
            out_dim as usize,
            expert_count as usize,
            used_experts as usize,
            tokens as usize,
        );

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "mul_mat_id noncontiguous ids mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_gated_delta_net_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 22,
            mem_buffer: None,
            no_alloc: false,
        });

        let s_v = 32_i64;
        let h_k = 1_i64;
        let h_v = 2_i64;
        let n_tokens = 1_i64;
        let n_seqs = 1_i64;

        let q = ctx
            .new_tensor_4d(
                TensorType::F32,
                s_v,
                h_k,
                n_tokens,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let k = ctx
            .new_tensor_4d(
                TensorType::F32,
                s_v,
                h_k,
                n_tokens,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let v = ctx
            .new_tensor_4d(
                TensorType::F32,
                s_v,
                h_v,
                n_tokens,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let g = ctx
            .new_tensor_4d(
                TensorType::F32,
                1,
                h_v,
                n_tokens,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let beta = ctx
            .new_tensor_4d(
                TensorType::F32,
                1,
                h_v,
                n_tokens,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let state = ctx
            .new_tensor_4d(
                TensorType::F32,
                s_v,
                s_v,
                h_v,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let result = ctx
            .gated_delta_net(q, k, v, g, beta, state, BufferUsage::Activations)
            .unwrap();

        let output = ctx
            .view_4d(
                result,
                s_v,
                h_v,
                n_tokens,
                n_seqs,
                ggml_row_size_for_type(TensorType::F32, s_v).unwrap(),
                ggml_row_size_for_type(TensorType::F32, s_v * h_v).unwrap(),
                ggml_row_size_for_type(TensorType::F32, s_v * h_v * n_tokens).unwrap(),
                0,
            )
            .unwrap();
        let new_state = ctx
            .view_4d(
                result,
                s_v,
                s_v,
                h_v,
                n_seqs,
                ggml_row_size_for_type(TensorType::F32, s_v).unwrap(),
                ggml_row_size_for_type(TensorType::F32, s_v * s_v).unwrap(),
                ggml_row_size_for_type(TensorType::F32, s_v * s_v * h_v).unwrap(),
                ggml_row_size_for_type(TensorType::F32, s_v * h_v * n_tokens * n_seqs).unwrap(),
            )
            .unwrap();

        let q_values = patterned_f32s((s_v * h_k * n_tokens * n_seqs) as usize, -0.2, 0.01);
        let k_values = patterned_f32s((s_v * h_k * n_tokens * n_seqs) as usize, 0.15, -0.008);
        let v_values = patterned_f32s((s_v * h_v * n_tokens * n_seqs) as usize, 0.05, 0.006);
        let g_values = vec![-0.3, 0.2];
        let beta_values = vec![0.7, 0.4];
        let state_values = patterned_f32s((s_v * s_v * h_v * n_seqs) as usize, -0.05, 0.0005);
        ctx.write_tensor_data(q, &f32s_to_bytes(&q_values)).unwrap();
        ctx.write_tensor_data(k, &f32s_to_bytes(&k_values)).unwrap();
        ctx.write_tensor_data(v, &f32s_to_bytes(&v_values)).unwrap();
        ctx.write_tensor_data(g, &f32s_to_bytes(&g_values)).unwrap();
        ctx.write_tensor_data(beta, &f32s_to_bytes(&beta_values))
            .unwrap();
        ctx.write_tensor_data(state, &f32s_to_bytes(&state_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, output).unwrap();
        graph.build_forward_expand(&ctx, new_state).unwrap();
        // Views are metadata-only (no plan node, no binding of their own): leaf them to read them back.
        graph.add_leaf(output);
        graph.add_leaf(new_state);

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[output, new_state]).unwrap();
        let actual_output = bytes_to_f32s(execution.outputs.get(&output).unwrap());
        let actual_state = bytes_to_f32s(execution.outputs.get(&new_state).unwrap());
        let (expected_output, expected_state) = cpu_gated_delta_net_f32(
            &q_values,
            &k_values,
            &v_values,
            &g_values,
            &beta_values,
            &state_values,
            s_v as usize,
            h_k as usize,
            h_v as usize,
            n_tokens as usize,
            n_seqs as usize,
        );

        assert_eq!(actual_output.len(), expected_output.len());
        for (a, e) in actual_output.iter().zip(expected_output.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "gated_delta_net output mismatch: actual={} expected={}",
                a,
                e
            );
        }

        assert_eq!(actual_state.len(), expected_state.len());
        for (a, e) in actual_state.iter().zip(expected_state.iter()) {
            assert!(
                (a - e).abs() < 1.0e-4,
                "gated_delta_net state mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    /// One gated_delta_net metal-vs-cpu comparison. `strided_qkv` feeds q/k/v
    /// as views of a packed `[qkv_dim, n_tokens, n_seqs]` tensor, the same
    /// shape the qwen35 runtime carves out of its conv output — the kernel
    /// must honor the per-token strides, not assume contiguity.
    #[cfg(target_os = "macos")]
    fn run_gated_delta_net_metal_case(
        s_v: i64,
        h_k: i64,
        h_v: i64,
        n_tokens: i64,
        n_seqs: i64,
        strided_qkv: bool,
    ) {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");
        let label = format!(
            "s_v={s_v} h_k={h_k} h_v={h_v} n_tokens={n_tokens} n_seqs={n_seqs} strided={strided_qkv}"
        );

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 24,
            mem_buffer: None,
            no_alloc: false,
        });
        let rs = |n: i64| ggml_row_size_for_type(TensorType::F32, n).unwrap();

        let qk_width = s_v * h_k;
        let v_width = s_v * h_v;
        let qkv_dim = 2 * qk_width + v_width;

        // Bounded pseudo-random data: linear ramps explode the recurrent state
        // (the gate is exponentiated per token), which would mask real errors
        // behind a relative tolerance. Golden-ratio hashing keeps values tame.
        let bounded = |len: usize, lo: f32, hi: f32, salt: f32| -> Vec<f32> {
            (0..len)
                .map(|i| lo + (hi - lo) * ((i as f32 + salt) * 0.618_034).fract())
                .collect()
        };
        let backing_values = bounded((qkv_dim * n_tokens * n_seqs) as usize, -0.25, 0.25, 0.31);
        let (q, k, v) = if strided_qkv {
            let backing = ctx
                .new_tensor_4d(
                    TensorType::F32,
                    qkv_dim,
                    n_tokens,
                    n_seqs,
                    1,
                    BufferUsage::Activations,
                )
                .unwrap();
            ctx.write_tensor_data(backing, &f32s_to_bytes(&backing_values))
                .unwrap();
            let q = ctx
                .view_4d(
                    backing,
                    s_v,
                    h_k,
                    n_tokens,
                    n_seqs,
                    rs(s_v),
                    rs(qkv_dim),
                    rs(qkv_dim * n_tokens),
                    0,
                )
                .unwrap();
            let k = ctx
                .view_4d(
                    backing,
                    s_v,
                    h_k,
                    n_tokens,
                    n_seqs,
                    rs(s_v),
                    rs(qkv_dim),
                    rs(qkv_dim * n_tokens),
                    rs(qk_width),
                )
                .unwrap();
            let v = ctx
                .view_4d(
                    backing,
                    s_v,
                    h_v,
                    n_tokens,
                    n_seqs,
                    rs(s_v),
                    rs(qkv_dim),
                    rs(qkv_dim * n_tokens),
                    rs(2 * qk_width),
                )
                .unwrap();
            (q, k, v)
        } else {
            let q = ctx
                .new_tensor_4d(
                    TensorType::F32,
                    s_v,
                    h_k,
                    n_tokens,
                    n_seqs,
                    BufferUsage::Activations,
                )
                .unwrap();
            let k = ctx
                .new_tensor_4d(
                    TensorType::F32,
                    s_v,
                    h_k,
                    n_tokens,
                    n_seqs,
                    BufferUsage::Activations,
                )
                .unwrap();
            let v = ctx
                .new_tensor_4d(
                    TensorType::F32,
                    s_v,
                    h_v,
                    n_tokens,
                    n_seqs,
                    BufferUsage::Activations,
                )
                .unwrap();
            (q, k, v)
        };

        let g = ctx
            .new_tensor_4d(
                TensorType::F32,
                1,
                h_v,
                n_tokens,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let beta = ctx
            .new_tensor_4d(
                TensorType::F32,
                1,
                h_v,
                n_tokens,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();
        let state = ctx
            .new_tensor_4d(
                TensorType::F32,
                s_v,
                s_v,
                h_v,
                n_seqs,
                BufferUsage::Activations,
            )
            .unwrap();

        // Contiguous cpu-side copies of q/k/v as `[s_v][h][token][seq]`.
        let extract = |offset: i64, heads: i64| -> Vec<f32> {
            let mut out = Vec::with_capacity((s_v * heads * n_tokens * n_seqs) as usize);
            for seq in 0..n_seqs {
                for token in 0..n_tokens {
                    for head in 0..heads {
                        for i in 0..s_v {
                            let idx = (seq * n_tokens + token) * qkv_dim + offset + head * s_v + i;
                            out.push(backing_values[idx as usize]);
                        }
                    }
                }
            }
            out
        };
        let (q_values, k_values, v_values) = if strided_qkv {
            (
                extract(0, h_k),
                extract(qk_width, h_k),
                extract(2 * qk_width, h_v),
            )
        } else {
            let q_values = bounded((s_v * h_k * n_tokens * n_seqs) as usize, -0.3, 0.3, 0.11);
            let k_values = bounded((s_v * h_k * n_tokens * n_seqs) as usize, -0.3, 0.3, 0.47);
            let v_values = bounded((s_v * h_v * n_tokens * n_seqs) as usize, -0.3, 0.3, 0.83);
            ctx.write_tensor_data(q, &f32s_to_bytes(&q_values)).unwrap();
            ctx.write_tensor_data(k, &f32s_to_bytes(&k_values)).unwrap();
            ctx.write_tensor_data(v, &f32s_to_bytes(&v_values)).unwrap();
            (q_values, k_values, v_values)
        };

        // Decay gates stay negative and beta stays in (0, 1), like the model's.
        let g_values = bounded((h_v * n_tokens * n_seqs) as usize, -0.9, -0.05, 0.29);
        let beta_values = bounded((h_v * n_tokens * n_seqs) as usize, 0.2, 0.9, 0.61);
        let state_values = bounded((s_v * s_v * h_v * n_seqs) as usize, -0.1, 0.1, 0.07);
        ctx.write_tensor_data(g, &f32s_to_bytes(&g_values)).unwrap();
        ctx.write_tensor_data(beta, &f32s_to_bytes(&beta_values))
            .unwrap();
        ctx.write_tensor_data(state, &f32s_to_bytes(&state_values))
            .unwrap();

        let result = ctx
            .gated_delta_net(q, k, v, g, beta, state, BufferUsage::Activations)
            .unwrap();
        let output = ctx
            .view_4d(
                result,
                s_v,
                h_v,
                n_tokens,
                n_seqs,
                rs(s_v),
                rs(s_v * h_v),
                rs(s_v * h_v * n_tokens),
                0,
            )
            .unwrap();
        let new_state = ctx
            .view_4d(
                result,
                s_v,
                s_v,
                h_v,
                n_seqs,
                rs(s_v),
                rs(s_v * s_v),
                rs(s_v * s_v * h_v),
                rs(s_v * h_v * n_tokens * n_seqs),
            )
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, output).unwrap();
        graph.build_forward_expand(&ctx, new_state).unwrap();
        // Views are metadata-only (no plan node, no binding of their own): leaf them to read them back.
        graph.add_leaf(output);
        graph.add_leaf(new_state);

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[output, new_state]).unwrap();
        let actual_output = bytes_to_f32s(execution.outputs.get(&output).unwrap());
        let actual_state = bytes_to_f32s(execution.outputs.get(&new_state).unwrap());
        let (expected_output, expected_state) = cpu_gated_delta_net_f32(
            &q_values,
            &k_values,
            &v_values,
            &g_values,
            &beta_values,
            &state_values,
            s_v as usize,
            h_k as usize,
            h_v as usize,
            n_tokens as usize,
            n_seqs as usize,
        );

        assert_eq!(actual_output.len(), expected_output.len(), "{label}");
        let mut max_diff = 0.0f32;
        for (index, (a, e)) in actual_output.iter().zip(expected_output.iter()).enumerate() {
            let diff = (a - e).abs();
            if diff > max_diff {
                max_diff = diff;
            }
            assert!(
                diff < 5.0e-4 * e.abs().max(1.0),
                "gated_delta_net output mismatch at {index} ({label}): actual={a} expected={e}"
            );
        }
        assert_eq!(actual_state.len(), expected_state.len(), "{label}");
        for (index, (a, e)) in actual_state.iter().zip(expected_state.iter()).enumerate() {
            assert!(
                (a - e).abs() < 5.0e-4 * e.abs().max(1.0),
                "gated_delta_net state mismatch at {index} ({label}): actual={a} expected={e}"
            );
        }
        eprintln!("gated_delta_net ok: {label} (max output diff {max_diff:.2e})");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_gated_delta_net_multi_token_on_metal_when_available() {
        for n_tokens in [1, 2, 3, 4, 5, 8] {
            run_gated_delta_net_metal_case(32, 1, 2, n_tokens, 1, false);
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_gated_delta_net_strided_views_on_metal_when_available() {
        for n_tokens in [1, 3, 4, 8] {
            run_gated_delta_net_metal_case(32, 2, 4, n_tokens, 1, true);
        }
        // Qwen3.5-shaped: 128-wide value heads.
        run_gated_delta_net_metal_case(128, 2, 4, 4, 1, true);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_conv_2d_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let kernel = ctx
            .new_tensor_4d(TensorType::F32, 3, 3, 2, 3, BufferUsage::Weights)
            .unwrap();
        let input = ctx
            .new_tensor_4d(TensorType::F32, 4, 3, 2, 1, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .conv_2d(kernel, input, 1, 1, 1, 1, 1, 1, BufferUsage::Activations)
            .unwrap();

        let kernel_values = patterned_f32s(3 * 3 * 2 * 3, -0.3, 0.025);
        let input_values = patterned_f32s(4 * 3 * 2, -0.2, 0.05);
        ctx.write_tensor_data(kernel, &f32s_to_bytes(&kernel_values))
            .unwrap();
        ctx.write_tensor_data(input, &f32s_to_bytes(&input_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_conv_2d_f32(
            &kernel_values,
            &input_values,
            3,
            3,
            2,
            3,
            4,
            3,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
        );

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "conv_2d output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_group_norm_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_4d(TensorType::F32, 3, 2, 4, 1, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .group_norm(src, 2, 1.0e-6, BufferUsage::Activations)
            .unwrap();

        let values = patterned_f32s(3 * 2 * 4, -0.6, 0.11);
        ctx.write_tensor_data(src, &f32s_to_bytes(&values)).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_group_norm_f32(&values, 3, 2, 4, 1, 2, 1.0e-6);

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-5,
                "group_norm output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_upscale_nearest_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_4d(TensorType::F32, 3, 2, 2, 1, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .upscale(
                src,
                2,
                ScaleMode::Nearest,
                false,
                false,
                BufferUsage::Activations,
            )
            .unwrap();

        let values = patterned_f32s(3 * 2 * 2, -0.4, 0.09);
        ctx.write_tensor_data(src, &f32s_to_bytes(&values)).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_upscale_nearest_f32(&values, 3, 2, 2, 1, 2);

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-6,
                "upscale nearest output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_repeat_channel_vector_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let shape_of = ctx
            .new_tensor_4d(TensorType::F32, 8, 6, 4, 1, BufferUsage::Activations)
            .unwrap();
        let vector = ctx
            .new_tensor_1d(TensorType::F32, 4, BufferUsage::Activations)
            .unwrap();
        let reshaped = ctx.reshape(vector, &[1, 1, 4, 1]).unwrap();
        let out = ctx
            .repeat(reshaped, shape_of, BufferUsage::Activations)
            .unwrap();

        let vector_values = vec![-0.35f32, 0.125, 0.7, -1.1];
        ctx.write_tensor_data(vector, &f32s_to_bytes(&vector_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_repeat_f32(&vector_values, 1, 1, 4, 1, 8, 6, 4, 1);

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-6,
                "repeat output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_channel_affine_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_4d(TensorType::F32, 8, 6, 4, 1, BufferUsage::Activations)
            .unwrap();
        let scale_vector = ctx
            .new_tensor_1d(TensorType::F32, 4, BufferUsage::Activations)
            .unwrap();
        let bias_vector = ctx
            .new_tensor_1d(TensorType::F32, 4, BufferUsage::Activations)
            .unwrap();
        let scale_reshaped = ctx.reshape(scale_vector, &[1, 1, 4, 1]).unwrap();
        let bias_reshaped = ctx.reshape(bias_vector, &[1, 1, 4, 1]).unwrap();
        let scale = ctx
            .repeat(scale_reshaped, src, BufferUsage::Activations)
            .unwrap();
        let bias = ctx
            .repeat(bias_reshaped, src, BufferUsage::Activations)
            .unwrap();
        let scaled = ctx
            .binary_like_a(Op::Mul, src, scale, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .binary_like_a(Op::Add, scaled, bias, BufferUsage::Activations)
            .unwrap();

        let src_values = patterned_f32s(8 * 6 * 4, -0.45, 0.017);
        let scale_values = vec![0.8f32, -0.35, 1.25, 0.5];
        let bias_values = vec![-0.2f32, 0.9, 0.15, -0.6];
        ctx.write_tensor_data(src, &f32s_to_bytes(&src_values))
            .unwrap();
        ctx.write_tensor_data(scale_vector, &f32s_to_bytes(&scale_values))
            .unwrap();
        ctx.write_tensor_data(bias_vector, &f32s_to_bytes(&bias_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let repeated_scale = cpu_repeat_f32(&scale_values, 1, 1, 4, 1, 8, 6, 4, 1);
        let repeated_bias = cpu_repeat_f32(&bias_values, 1, 1, 4, 1, 8, 6, 4, 1);
        let expected = src_values
            .iter()
            .zip(repeated_scale.iter())
            .zip(repeated_bias.iter())
            .map(|((src, scale), bias)| src * scale + bias)
            .collect::<Vec<_>>();

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 1.0e-6,
                "channel affine output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_large_upscale_conv_bias_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 32 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_4d(TensorType::F32, 64, 48, 4, 1, BufferUsage::Activations)
            .unwrap();
        let weights = ctx
            .new_tensor_4d(TensorType::F32, 3, 3, 4, 3, BufferUsage::Weights)
            .unwrap();
        let bias_vector = ctx
            .new_tensor_1d(TensorType::F32, 3, BufferUsage::Weights)
            .unwrap();
        let upscaled = ctx
            .upscale(
                src,
                2,
                ScaleMode::Nearest,
                false,
                false,
                BufferUsage::Activations,
            )
            .unwrap();
        let conv = ctx
            .conv_2d(
                weights,
                upscaled,
                1,
                1,
                1,
                1,
                1,
                1,
                BufferUsage::Activations,
            )
            .unwrap();
        let bias_reshaped = ctx.reshape(bias_vector, &[1, 1, 3, 1]).unwrap();
        let bias = ctx
            .repeat(bias_reshaped, conv, BufferUsage::Activations)
            .unwrap();
        let out = ctx
            .binary_like_a(Op::Add, conv, bias, BufferUsage::Activations)
            .unwrap();

        let src_values = patterned_f32s(64 * 48 * 4, -0.3, 0.0007);
        let weight_values = patterned_f32s(3 * 3 * 4 * 3, -0.12, 0.003);
        let bias_values = vec![0.05f32, -0.15, 0.3];
        ctx.write_tensor_data(src, &f32s_to_bytes(&src_values))
            .unwrap();
        ctx.write_tensor_data(weights, &f32s_to_bytes(&weight_values))
            .unwrap();
        ctx.write_tensor_data(bias_vector, &f32s_to_bytes(&bias_values))
            .unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());

        let upscaled_expected = cpu_upscale_nearest_f32(&src_values, 64, 48, 4, 1, 2);
        let conv_expected = cpu_conv_2d_f32(
            &weight_values,
            &upscaled_expected,
            3,
            3,
            4,
            3,
            128,
            96,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
        );
        let repeated_bias = cpu_repeat_f32(&bias_values, 1, 1, 3, 1, 128, 96, 3, 1);
        let expected = conv_expected
            .iter()
            .zip(repeated_bias.iter())
            .map(|(conv, bias)| conv + bias)
            .collect::<Vec<_>>();

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 2.0e-4,
                "large upscale->conv->bias output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_large_group_norm_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 96 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let width = 256usize;
        let height = 256usize;
        let channels = 128usize;
        let batch = 1usize;
        let groups = 32usize;
        let src = ctx
            .new_tensor_4d(
                TensorType::F32,
                width as i64,
                height as i64,
                channels as i64,
                batch as i64,
                BufferUsage::Activations,
            )
            .unwrap();
        let out = ctx
            .group_norm(src, groups as i32, 1.0e-6, BufferUsage::Activations)
            .unwrap();

        let values = hashed_f32s(
            width * height * channels * batch,
            0x1234_5678,
            0.85,
            -0.1,
            0.7,
        );
        ctx.write_tensor_data(src, &f32s_to_bytes(&values)).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_group_norm_f32(&values, width, height, channels, batch, groups, 1.0e-6);

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - e).abs() < 2.0e-4,
                "large group_norm output mismatch: actual={} expected={}",
                a,
                e
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn executes_large_silu_graph_on_metal_when_available() {
        let runtime = MetalRuntime::new().expect("a working Metal device is required");

        let mut ctx = Context::new(InitParams {
            mem_size: 96 << 20,
            mem_buffer: None,
            no_alloc: false,
        });

        let width = 256usize;
        let height = 256usize;
        let channels = 128usize;
        let batch = 1usize;
        let src = ctx
            .new_tensor_4d(
                TensorType::F32,
                width as i64,
                height as i64,
                channels as i64,
                batch as i64,
                BufferUsage::Activations,
            )
            .unwrap();
        let out = ctx
            .unary(src, UnaryOp::Silu, BufferUsage::Activations)
            .unwrap();

        let values = hashed_f32s(
            width * height * channels * batch,
            0x8765_4321,
            1.1,
            0.0,
            1.3,
        );
        ctx.write_tensor_data(src, &f32s_to_bytes(&values)).unwrap();

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, out).unwrap();

        let prepared = prepare_graph(&ctx, &graph, runtime.features()).unwrap();
        let session = MetalGraphSession::from_runtime(
            runtime,
            &ctx,
            &prepared,
            BufferStorageMode::Shared,
            BufferStorageMode::Shared,
        )
        .unwrap();

        let execution = session.execute(&ctx, &[], &[out]).unwrap();
        let actual = bytes_to_f32s(execution.outputs.get(&out).unwrap());
        let expected = cpu_silu_f32(&values);

        assert_eq!(actual.len(), expected.len());
        for (index, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
            let x = index % width;
            let y = (index / width) % height;
            let c = (index / (width * height)) % channels;
            assert!(
                (a - e).abs() < 1.0e-6,
                "large silu output mismatch at index={} x={} y={} c={}: actual={} expected={}",
                index,
                x,
                y,
                c,
                a,
                e
            );
        }
    }

    #[cfg(target_os = "macos")]
    fn cpu_rope_norm_f32(
        src: &[f32],
        positions: &[i32],
        n_dims: usize,
        n_heads: usize,
        n_tokens: usize,
    ) -> Vec<f32> {
        let ne0 = n_dims;
        let mut dst = src.to_vec();
        for token in 0..n_tokens {
            let theta_base = positions[token] as f32;
            for head in 0..n_heads {
                let base = (token * n_heads + head) * ne0;
                let mut i0 = 0usize;
                while i0 < ne0 {
                    let theta = theta_base * 10_000f32.powf(-(i0 as f32) / (n_dims as f32));
                    let cos_theta = theta.cos();
                    let sin_theta = theta.sin();
                    let x0 = src[base + i0];
                    let x1 = src[base + i0 + 1];
                    dst[base + i0] = x0 * cos_theta - x1 * sin_theta;
                    dst[base + i0 + 1] = x0 * sin_theta + x1 * cos_theta;
                    i0 += 2;
                }
            }
        }
        dst
    }

    #[cfg(target_os = "macos")]
    fn cpu_conv_2d_f32(
        weights: &[f32],
        input: &[f32],
        kw: usize,
        kh: usize,
        ic: usize,
        oc: usize,
        iw: usize,
        ih: usize,
        batch: usize,
        stride_x: usize,
        stride_y: usize,
        pad_x: usize,
        pad_y: usize,
        dil_x: usize,
        dil_y: usize,
    ) -> Vec<f32> {
        let ow = (iw + 2 * pad_x - dil_x * (kw - 1) - 1) / stride_x + 1;
        let oh = (ih + 2 * pad_y - dil_y * (kh - 1) - 1) / stride_y + 1;
        let mut out = vec![0.0f32; ow * oh * oc * batch];

        for n in 0..batch {
            for out_channel in 0..oc {
                for oy in 0..oh {
                    for ox in 0..ow {
                        let mut acc = 0.0f32;
                        let base_x = ox * stride_x;
                        let base_y = oy * stride_y;
                        for in_channel in 0..ic {
                            for ky in 0..kh {
                                let iy = base_y + ky * dil_y;
                                if iy < pad_y || iy >= ih + pad_y {
                                    continue;
                                }
                                let iy = iy - pad_y;
                                for kx in 0..kw {
                                    let ix = base_x + kx * dil_x;
                                    if ix < pad_x || ix >= iw + pad_x {
                                        continue;
                                    }
                                    let ix = ix - pad_x;
                                    let weight_idx =
                                        (((out_channel * ic + in_channel) * kh + ky) * kw) + kx;
                                    let input_idx = (((n * ic + in_channel) * ih + iy) * iw) + ix;
                                    acc += weights[weight_idx] * input[input_idx];
                                }
                            }
                        }
                        let out_idx = (((n * oc + out_channel) * oh + oy) * ow) + ox;
                        out[out_idx] = acc;
                    }
                }
            }
        }

        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_group_norm_f32(
        input: &[f32],
        width: usize,
        height: usize,
        channels: usize,
        batch: usize,
        groups: usize,
        epsilon: f32,
    ) -> Vec<f32> {
        let mut out = input.to_vec();
        let channels_per_group = channels / groups;
        let group_len = width * height * channels_per_group;

        for b in 0..batch {
            for g in 0..groups {
                let channel_start = g * channels_per_group;
                let mut mean = 0.0f32;
                for c in 0..channels_per_group {
                    for y in 0..height {
                        for x in 0..width {
                            let idx =
                                (((b * channels + channel_start + c) * height + y) * width) + x;
                            mean += input[idx];
                        }
                    }
                }
                mean /= group_len as f32;

                let mut variance = 0.0f32;
                for c in 0..channels_per_group {
                    for y in 0..height {
                        for x in 0..width {
                            let idx =
                                (((b * channels + channel_start + c) * height + y) * width) + x;
                            let centered = input[idx] - mean;
                            variance += centered * centered;
                        }
                    }
                }
                variance /= group_len as f32;
                let scale = 1.0f32 / (variance + epsilon).sqrt();

                for c in 0..channels_per_group {
                    for y in 0..height {
                        for x in 0..width {
                            let idx =
                                (((b * channels + channel_start + c) * height + y) * width) + x;
                            out[idx] = (input[idx] - mean) * scale;
                        }
                    }
                }
            }
        }

        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_upscale_nearest_f32(
        input: &[f32],
        width: usize,
        height: usize,
        channels: usize,
        batch: usize,
        scale: usize,
    ) -> Vec<f32> {
        let out_width = width * scale;
        let out_height = height * scale;
        let mut out = vec![0.0f32; out_width * out_height * channels * batch];

        for b in 0..batch {
            for c in 0..channels {
                for y in 0..out_height {
                    for x in 0..out_width {
                        let src_x = x / scale;
                        let src_y = y / scale;
                        let src_idx = (((b * channels + c) * height + src_y) * width) + src_x;
                        let dst_idx = (((b * channels + c) * out_height + y) * out_width) + x;
                        out[dst_idx] = input[src_idx];
                    }
                }
            }
        }

        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_repeat_f32(
        input: &[f32],
        src_width: usize,
        src_height: usize,
        src_channels: usize,
        src_batch: usize,
        dst_width: usize,
        dst_height: usize,
        dst_channels: usize,
        dst_batch: usize,
    ) -> Vec<f32> {
        let mut out = vec![0.0f32; dst_width * dst_height * dst_channels * dst_batch];
        for b in 0..dst_batch {
            let src_b = b % src_batch;
            for c in 0..dst_channels {
                let src_c = c % src_channels;
                for y in 0..dst_height {
                    let src_y = y % src_height;
                    for x in 0..dst_width {
                        let src_x = x % src_width;
                        let src_idx = (((src_b * src_channels + src_c) * src_height + src_y)
                            * src_width)
                            + src_x;
                        let dst_idx = (((b * dst_channels + c) * dst_height + y) * dst_width) + x;
                        out[dst_idx] = input[src_idx];
                    }
                }
            }
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_silu_f32(input: &[f32]) -> Vec<f32> {
        input
            .iter()
            .map(|value| *value / (1.0f32 + (-*value).exp()))
            .collect()
    }

    #[cfg(target_os = "macos")]
    fn f32s_to_bytes(values: &[f32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(values.len() * std::mem::size_of::<f32>());
        for value in values {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn interleave_query_gate_values(
        query_values: &[f32],
        gate_values: &[f32],
        head_dim: usize,
        head_count: usize,
        n_tokens: usize,
    ) -> Vec<f32> {
        assert_eq!(query_values.len(), head_dim * head_count * n_tokens);
        assert_eq!(gate_values.len(), query_values.len());
        let token_width = head_dim * head_count;
        let mut out = vec![0.0f32; query_values.len() + gate_values.len()];
        for token in 0..n_tokens {
            for head in 0..head_count {
                let q_src = (token * head_count + head) * head_dim;
                let qg_dst = token * 2 * token_width + head * 2 * head_dim;
                out[qg_dst..qg_dst + head_dim]
                    .copy_from_slice(&query_values[q_src..q_src + head_dim]);
                out[qg_dst + head_dim..qg_dst + 2 * head_dim]
                    .copy_from_slice(&gate_values[q_src..q_src + head_dim]);
            }
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cast_tensor_to_type(
        ctx: &mut Context,
        src: TensorId,
        ty: TensorType,
    ) -> Result<TensorId, String> {
        let src_tensor = ctx
            .tensor(src)
            .ok_or_else(|| format!("invalid cast source tensor {}", src))?
            .clone();
        if src_tensor.desc.ty == ty {
            return Ok(src);
        }
        let dst = ctx.new_tensor(
            ty,
            src_tensor.desc.layout.rank(),
            src_tensor.desc.layout.extents(),
            BufferUsage::Activations,
        )?;
        ctx.cpy(src, dst, BufferUsage::Activations)
    }

    #[cfg(target_os = "macos")]
    fn build_flash_attn_like_mha(
        ctx: &mut Context,
        q: TensorId,
        k: TensorId,
        v: TensorId,
        mask: Option<TensorId>,
    ) -> Result<TensorId, String> {
        let q_tensor = ctx
            .tensor(q)
            .ok_or_else(|| format!("invalid q tensor {}", q))?
            .clone();
        let q = ctx.view_4d(
            q,
            q_tensor.ne[0],
            q_tensor.ne[1],
            q_tensor.ne[2],
            q_tensor.ne[3],
            q_tensor.nb[1],
            q_tensor.nb[2],
            q_tensor.nb[3],
            0,
        )?;
        let q = ctx.permute(q, [0, 2, 1, 3])?;
        let k = ctx.permute(k, [0, 2, 1, 3])?;
        let v = ctx.permute(v, [0, 2, 1, 3])?;
        let k = cast_tensor_to_type(ctx, k, TensorType::F16)?;
        let v = cast_tensor_to_type(ctx, v, TensorType::F16)?;
        let attn = ctx.flash_attn_ext(
            q,
            k,
            v,
            mask,
            1.0 / (q_tensor.ne[0] as f32).sqrt(),
            0.0,
            0.0,
            BufferUsage::Activations,
        )?;
        ctx.flash_attn_ext_set_prec(attn, crate::Prec::F32)?;
        Ok(attn)
    }

    #[cfg(target_os = "macos")]
    fn i32s_to_bytes(values: &[i32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(values.len() * std::mem::size_of::<i32>());
        for value in values {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn bytes_to_i32s(bytes: &[u8]) -> Vec<i32> {
        bytes
            .chunks_exact(std::mem::size_of::<i32>())
            .map(|chunk| i32::from_le_bytes(chunk.try_into().unwrap()))
            .collect()
    }

    #[cfg(target_os = "macos")]
    fn bytes_to_f32s(bytes: &[u8]) -> Vec<f32> {
        bytes
            .chunks_exact(std::mem::size_of::<f32>())
            .map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap()))
            .collect()
    }

    #[cfg(target_os = "macos")]
    fn patterned_f32s(len: usize, base: f32, step: f32) -> Vec<f32> {
        (0..len).map(|i| base + step * (i as f32)).collect()
    }

    #[cfg(target_os = "macos")]
    fn hashed_f32s(len: usize, seed: u32, scale: f32, bias: f32, harmonic: f32) -> Vec<f32> {
        let mut state = seed;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let signed = (((state >> 9) & 0x7fff) as f32) / 16384.0 - 1.0;
            let ripple = ((i % 29) as f32 - 14.0) * 0.0137;
            let wave = (((i * 17 + 11) % 37) as f32 - 18.0) * 0.0079 * harmonic;
            out.push((signed * scale + ripple + wave + bias) as f32);
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn patterned_q5k_tensor_bytes(rows: usize, width: usize) -> Vec<u8> {
        assert_eq!(width % 256, 0);
        let row_bytes = ggml_row_size_for_type(TensorType::Q5K, width as i64).unwrap();
        let block_bytes = ggml_row_size_for_type(TensorType::Q5K, 256).unwrap();
        let mut out = vec![0_u8; row_bytes * rows];
        for row in 0..rows {
            let base = row * row_bytes;
            for block in 0..(width / 256) {
                let block_base = base + block * block_bytes;
                let d = f32_to_f16(0.25 + row as f32 * 0.03125 + block as f32 * 0.0078125);
                let dmin = f32_to_f16(0.125 + row as f32 * 0.015625 + block as f32 * 0.00390625);
                out[block_base..block_base + 2].copy_from_slice(&d.to_le_bytes());
                out[block_base + 2..block_base + 4].copy_from_slice(&dmin.to_le_bytes());
                for i in 0..12 {
                    out[block_base + 4 + i] = ((row * 17 + block * 13 + i * 11) & 0xFF) as u8;
                }
                for i in 0..32 {
                    out[block_base + 16 + i] = ((row * 29 + block * 19 + i * 7) & 0xFF) as u8;
                }
                for i in 0..128 {
                    out[block_base + 48 + i] = ((row * 37 + block * 23 + i * 5) & 0xFF) as u8;
                }
            }
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_softmax_rows_f32(values: &[f32], row_len: usize) -> Vec<f32> {
        let mut out = vec![0.0; values.len()];
        for row in 0..(values.len() / row_len) {
            let slice = &values[row * row_len..(row + 1) * row_len];
            let max = slice
                .iter()
                .copied()
                .fold(f32::NEG_INFINITY, |acc, v| acc.max(v));
            let mut sum = 0.0f32;
            for (i, value) in slice.iter().enumerate() {
                let exp = (*value - max).exp();
                out[row * row_len + i] = exp;
                sum += exp;
            }
            for i in 0..row_len {
                out[row * row_len + i] /= sum;
            }
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_get_rows_f32(values: &[f32], width: usize, rows: &[i32]) -> Vec<f32> {
        let mut out = Vec::with_capacity(width * rows.len());
        for &row in rows {
            let row = usize::try_from(row).unwrap();
            let start = row * width;
            let end = start + width;
            out.extend_from_slice(&values[start..end]);
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_mul_mat_f32(
        weights: &[f32],
        input: &[f32],
        in_dim: usize,
        out_dim: usize,
        tokens: usize,
    ) -> Vec<f32> {
        let mut out = vec![0.0f32; out_dim * tokens];
        for token in 0..tokens {
            for row in 0..out_dim {
                let mut acc = 0.0f32;
                for col in 0..in_dim {
                    let w_idx = row * in_dim + col;
                    let x_idx = token * in_dim + col;
                    acc += weights[w_idx] * input[x_idx];
                }
                out[token * out_dim + row] = acc;
            }
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_get_rows_q5k(src: &[u8], width: usize, n_rows: usize, rows: &[i32]) -> Vec<f32> {
        assert_eq!(width % 256, 0);
        let row_bytes = ggml_row_size_for_type(TensorType::Q5K, width as i64).unwrap();
        assert_eq!(src.len(), row_bytes * n_rows);

        let mut out = Vec::with_capacity(width * rows.len());
        for &row in rows {
            let row = usize::try_from(row).unwrap();
            let row_bytes_src = &src[row * row_bytes..(row + 1) * row_bytes];
            dequantize_row_q5k_bytes(row_bytes_src, width, &mut out);
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn dequantize_row_q5k_bytes(row_src: &[u8], width: usize, out: &mut Vec<f32>) {
        assert_eq!(width % 256, 0);
        let block_bytes = ggml_row_size_for_type(TensorType::Q5K, 256).unwrap();
        assert_eq!(row_src.len(), block_bytes * (width / 256));

        for block in row_src.chunks_exact(block_bytes) {
            let d = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
            let dmin = f16_to_f32(u16::from_le_bytes([block[2], block[3]]));
            let scales = &block[4..16];
            let qh = &block[16..48];
            let qs = &block[48..176];

            let mut is = 0usize;
            let mut u1 = 1u8;
            let mut u2 = 2u8;
            let mut ql_offset = 0usize;
            for _ in 0..4 {
                let (sc1, m1) = get_scale_min_k4(is + 0, scales);
                let (sc2, m2) = get_scale_min_k4(is + 1, scales);
                let d1 = d * sc1 as f32;
                let d2 = d * sc2 as f32;
                let m1 = dmin * m1 as f32;
                let m2 = dmin * m2 as f32;
                let ql = &qs[ql_offset..ql_offset + 32];
                for l in 0..32 {
                    out.push(
                        d1 * (((ql[l] & 0x0F) as f32) + if (qh[l] & u1) != 0 { 16.0 } else { 0.0 })
                            - m1,
                    );
                }
                for l in 0..32 {
                    out.push(
                        d2 * (((ql[l] >> 4) as f32) + if (qh[l] & u2) != 0 { 16.0 } else { 0.0 })
                            - m2,
                    );
                }
                ql_offset += 32;
                is += 2;
                u1 <<= 2;
                u2 <<= 2;
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn get_scale_min_k4(j: usize, q: &[u8]) -> (u8, u8) {
        if j < 4 {
            (q[j] & 63, q[j + 4] & 63)
        } else {
            (
                (q[j + 4] & 0x0F) | ((q[j - 4] >> 6) << 4),
                (q[j + 4] >> 4) | ((q[j] >> 6) << 4),
            )
        }
    }

    #[cfg(target_os = "macos")]
    fn cpu_sum_rows_f32(values: &[f32], row_len: usize) -> Vec<f32> {
        let mut out = vec![0.0; values.len() / row_len];
        for row in 0..out.len() {
            out[row] = values[row * row_len..(row + 1) * row_len]
                .iter()
                .copied()
                .sum();
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_top_k_rows_i32(values: &[f32], row_len: usize, k: usize) -> Vec<i32> {
        let mut out = Vec::with_capacity((values.len() / row_len) * k);
        for row in 0..(values.len() / row_len) {
            let mut indices = (0..row_len).collect::<Vec<_>>();
            indices
                .sort_by(|&a, &b| values[row * row_len + b].total_cmp(&values[row * row_len + a]));
            out.extend(indices.into_iter().take(k).map(|idx| idx as i32));
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_argsort_rows_i32(values: &[f32], row_len: usize) -> Vec<i32> {
        let mut out = Vec::with_capacity(values.len());
        for row in 0..(values.len() / row_len) {
            let mut indices = (0..row_len).collect::<Vec<_>>();
            indices
                .sort_by(|&a, &b| values[row * row_len + a].total_cmp(&values[row * row_len + b]));
            out.extend(indices.into_iter().map(|idx| idx as i32));
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_add_id_f32(
        src0: &[f32],
        bias: &[f32],
        ids: &[i32],
        width: usize,
        used_experts: usize,
        tokens: usize,
        total_experts: usize,
    ) -> Vec<f32> {
        let mut out = src0.to_vec();
        for token in 0..tokens {
            for slot in 0..used_experts {
                let expert = ids[token * used_experts + slot] as usize;
                for i in 0..width {
                    let dst_idx = token * used_experts * width + slot * width + i;
                    out[dst_idx] += bias[expert * width + i];
                }
            }
        }
        let _ = total_experts;
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_mul_mat_id_f32(
        experts: &[f32],
        input: &[f32],
        ids: &[i32],
        in_dim: usize,
        out_dim: usize,
        expert_count: usize,
        used_experts: usize,
        tokens: usize,
    ) -> Vec<f32> {
        let mut out = vec![0.0f32; out_dim * used_experts * tokens];
        for token in 0..tokens {
            for slot in 0..used_experts {
                let expert = ids[token * used_experts + slot] as usize;
                for o in 0..out_dim {
                    let mut acc = 0.0f32;
                    for i in 0..in_dim {
                        let w_idx = expert * (in_dim * out_dim) + o * in_dim + i;
                        let x_idx = token * in_dim + i;
                        acc += experts[w_idx] * input[x_idx];
                    }
                    out[token * used_experts * out_dim + slot * out_dim + o] = acc;
                }
            }
        }
        let _ = expert_count;
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_mul_mat_q5k_f32(
        weights: &[u8],
        input: &[f32],
        in_dim: usize,
        out_dim: usize,
        tokens: usize,
    ) -> Vec<f32> {
        let row_ids = (0..out_dim).map(|row| row as i32).collect::<Vec<_>>();
        let weights = cpu_get_rows_q5k(weights, in_dim, out_dim, &row_ids);
        let mut out = vec![0.0f32; out_dim * tokens];
        for token in 0..tokens {
            for row in 0..out_dim {
                let mut acc = 0.0f32;
                for col in 0..in_dim {
                    let w_idx = row * in_dim + col;
                    let x_idx = token * in_dim + col;
                    acc += weights[w_idx] * input[x_idx];
                }
                out[token * out_dim + row] = acc;
            }
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_get_rows_3d_f32(
        values: &[f32],
        width: usize,
        source_rows: usize,
        tokens: usize,
        ids: &[i32],
        top_k: usize,
    ) -> Vec<f32> {
        let mut out = vec![0.0f32; width * top_k * tokens];
        for token in 0..tokens {
            for slot in 0..top_k {
                let row = ids[token * top_k + slot] as usize;
                for channel in 0..width {
                    let src_idx = (token * source_rows + row) * width + channel;
                    let dst_idx = (token * top_k + slot) * width + channel;
                    out[dst_idx] = values[src_idx];
                }
            }
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_gated_delta_net_f32(
        q: &[f32],
        k: &[f32],
        v: &[f32],
        g: &[f32],
        beta: &[f32],
        state: &[f32],
        s_v: usize,
        h_k: usize,
        h_v: usize,
        n_tokens: usize,
        n_seqs: usize,
    ) -> (Vec<f32>, Vec<f32>) {
        assert_eq!(q.len(), s_v * h_k * n_tokens * n_seqs);
        assert_eq!(k.len(), s_v * h_k * n_tokens * n_seqs);
        assert_eq!(v.len(), s_v * h_v * n_tokens * n_seqs);
        assert_eq!(beta.len(), h_v * n_tokens * n_seqs);
        assert_eq!(state.len(), s_v * s_v * h_v * n_seqs);
        assert!(
            g.len() == h_v * n_tokens * n_seqs || g.len() == s_v * h_v * n_tokens * n_seqs,
            "gate tensor must be scalar or per-channel"
        );

        let kda = g.len() == s_v * h_v * n_tokens * n_seqs;
        let scale = 1.0f32 / (s_v as f32).sqrt();
        let mut attn_out = vec![0.0f32; s_v * h_v * n_tokens * n_seqs];
        let mut state_out = state.to_vec();
        let mut delta = vec![0.0f32; s_v];

        for seq in 0..n_seqs {
            for head in 0..h_v {
                let q_head = head % h_k;
                let k_head = head % h_k;
                let state_base = (seq * h_v + head) * s_v * s_v;

                for token in 0..n_tokens {
                    let q_base = ((seq * n_tokens + token) * h_k + q_head) * s_v;
                    let k_base = ((seq * n_tokens + token) * h_k + k_head) * s_v;
                    let v_base = ((seq * n_tokens + token) * h_v + head) * s_v;
                    let beta_idx = (seq * n_tokens + token) * h_v + head;
                    let beta_val = beta[beta_idx];

                    if kda {
                        let g_base = ((seq * n_tokens + token) * h_v + head) * s_v;
                        for row in 0..s_v {
                            let row_base = state_base + row * s_v;
                            for col in 0..s_v {
                                state_out[row_base + col] *= g[g_base + col].exp();
                            }
                        }
                    } else {
                        let g_exp = g[beta_idx].exp();
                        for idx in 0..(s_v * s_v) {
                            state_out[state_base + idx] *= g_exp;
                        }
                    }

                    for row in 0..s_v {
                        let row_base = state_base + row * s_v;
                        let mut sum = 0.0f32;
                        for col in 0..s_v {
                            sum += state_out[row_base + col] * k[k_base + col];
                        }
                        delta[row] = (v[v_base + row] - sum) * beta_val;
                    }

                    for row in 0..s_v {
                        let row_base = state_base + row * s_v;
                        for col in 0..s_v {
                            state_out[row_base + col] += k[k_base + col] * delta[row];
                        }
                    }

                    let out_base = ((seq * n_tokens + token) * h_v + head) * s_v;
                    for row in 0..s_v {
                        let row_base = state_base + row * s_v;
                        let mut sum = 0.0f32;
                        for col in 0..s_v {
                            sum += state_out[row_base + col] * q[q_base + col];
                        }
                        attn_out[out_base + row] = sum * scale;
                    }
                }
            }
        }

        (attn_out, state_out)
    }

    #[cfg(target_os = "macos")]
    fn cpu_solve_tri_f32(a: &[f32], b: &[f32], n: usize, k: usize, batches: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; b.len()];
        for batch in 0..batches {
            let a_batch = &a[batch * n * n..(batch + 1) * n * n];
            let b_batch = &b[batch * k * n..(batch + 1) * k * n];
            let out_batch = &mut out[batch * k * n..(batch + 1) * k * n];
            for col in 0..k {
                for row in 0..n {
                    let mut sum = 0.0f32;
                    for idx in 0..row {
                        sum += a_batch[row * n + idx] * out_batch[col + idx * k];
                    }
                    out_batch[col + row * k] =
                        (b_batch[col + row * k] - sum) / a_batch[row * n + row];
                }
            }
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_broadcast_mul_dim1(a: &[f32], b: &[f32], cs: usize, s: usize, h: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; a.len()];
        for head in 0..h {
            for row in 0..s {
                for col in 0..cs {
                    let a_idx = ((head * s + row) * cs) + col;
                    let b_idx = head * cs + col;
                    out[a_idx] = a[a_idx] * b[b_idx];
                }
            }
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_broadcast_mul_dim0(a: &[f32], b: &[f32], s: usize, cs: usize, h: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; a.len()];
        for head in 0..h {
            for row in 0..cs {
                for col in 0..s {
                    let a_idx = ((head * cs + row) * s) + col;
                    let b_idx = head * cs + row;
                    out[a_idx] = a[a_idx] * b[b_idx];
                }
            }
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn cpu_flash_attn_f32(
        q: &[f32],
        k: &[f32],
        v: &[f32],
        d: usize,
        n_q: usize,
        n_kv: usize,
    ) -> Vec<f32> {
        let mut out = vec![0.0f32; d * n_q];
        for iq in 0..n_q {
            let q_row = &q[iq * d..(iq + 1) * d];
            let mut scores = vec![0.0f32; n_kv];
            for ik in 0..n_kv {
                let k_row = &k[ik * d..(ik + 1) * d];
                let mut dot = 0.0f32;
                for i in 0..d {
                    dot += q_row[i] * k_row[i];
                }
                scores[ik] = dot / (d as f32).sqrt();
            }
            let max_score = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let mut sum = 0.0f32;
            for score in &mut scores {
                *score = (*score - max_score).exp();
                sum += *score;
            }
            for score in &mut scores {
                *score /= sum.max(f32::MIN_POSITIVE);
            }
            for ik in 0..n_kv {
                let v_row = &v[ik * d..(ik + 1) * d];
                let w = scores[ik];
                for i in 0..d {
                    out[iq * d + i] += w * v_row[i];
                }
            }
        }
        out
    }
}
