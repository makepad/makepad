//! The Qwen3.5 hybrid block shared by every ACE Music V1 Flash tower: the
//! looped language model, the two causal text encoders and the bidirectional
//! DiT. Three layers of gated delta net are followed by one of gated full
//! attention. The blocks are ggml IR, so CUDA and Metal run the same graph.
//!
//! Two stored conventions are folded away when the weights load:
//! - `input_layernorm`, `post_attention_layernorm`, `q_norm`, `k_norm` and the
//!   final norm are zero-centred (`1 + w`); `linear_attn.norm` is not.
//! - the decay is stored as `A_log`; the graph multiplies by `-exp(A_log)`.

use crate::backend::{DeviceGraphSession, DeviceRuntime, GraphDevice};
use crate::yue2_graph::{arena_context, bytes_f32, compile_family, leaf, padded, write_metal_tensor};
use crate::{DiffusionError, Result};
use makepad_ai_llm::{
    BufferUsage, Context, GluOp, Graph, Op, TensorId, TensorType, UnaryOp, GGML_ROPE_TYPE_NEOX,
};
use std::collections::HashMap;

pub(crate) type IrResult<T> = std::result::Result<T, String>;
pub(crate) const ACT: BufferUsage = BufferUsage::Activations;
/// Attention keys are padded to this multiple: below it CUDA leaves the
/// tensor-core kernels.
pub(crate) const KEY_ALIGN: usize = 256;
/// Elements converted at a time while a weight loads.
const READ_ELEMENTS: usize = 4 << 20;

#[derive(Clone, Debug, PartialEq)]
pub struct Qwen35Config {
    pub hidden: usize,
    pub ff: usize,
    pub layers: usize,
    pub heads: usize,
    pub kv_heads: usize,
    pub head_dim: usize,
    pub gdn_heads: usize,
    pub gdn_dim: usize,
    pub conv_kernel: usize,
    pub rope_dims: usize,
    pub rope_theta: f32,
    pub eps: f32,
}

impl Qwen35Config {
    /// Qwen3.5-2B: the language model and the DiT backbone.
    pub const LARGE: Self = Self {
        hidden: 2048, ff: 6144, layers: 24, heads: 8, kv_heads: 2, head_dim: 256,
        gdn_heads: 16, gdn_dim: 128, conv_kernel: 4, rope_dims: 64, rope_theta: 1.0e7, eps: 1.0e-6,
    };
    /// Qwen3.5-0.8B: the prompt and lyrics encoders. Attention stays 2048 wide.
    pub const SMALL: Self = Self { hidden: 1024, ff: 3584, ..Self::LARGE };

    /// Every fourth layer is full attention; the others are linear.
    pub fn is_full(&self, layer: usize) -> bool { layer % 4 == 3 }
    pub fn attn_width(&self) -> usize { self.heads * self.head_dim }
    pub fn kv_width(&self) -> usize { self.kv_heads * self.head_dim }
    pub fn gdn_width(&self) -> usize { self.gdn_heads * self.gdn_dim }
    pub(crate) fn conv_state_len(&self) -> usize { (self.conv_kernel - 1) * 3 * self.gdn_width() }
    pub(crate) fn ssm_state_len(&self) -> usize { self.gdn_dim * self.gdn_dim * self.gdn_heads }
    pub(crate) fn gdn_state_bytes(&self) -> usize {
        padded(self.conv_state_len() * 4) + padded(self.ssm_state_len() * 4)
    }
    pub(crate) fn kv_bytes(&self, capacity: usize) -> usize { 2 * padded(self.kv_width() * capacity * 2) }
}

/// Where a tower's tensors come from: a safetensors file, or a test's map.
pub trait WeightSource {
    fn shape(&self, name: &str) -> Option<Vec<u64>>;
    /// `count` rows along the leading axis, converted to f32.
    fn rows_f32(&self, name: &str, first: usize, count: usize) -> Result<Vec<f32>>;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Pack {
    F32,
    /// BF16, or F16 on a Metal device without bfloat.
    Half,
    Q8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Fold {
    Keep,
    /// A zero-centred RMS norm weight.
    AddOne,
    /// The delta net decay.
    NegExp,
}

pub(crate) struct WeightSpec {
    pub name: String,
    /// The tensor in the file this one reads.
    pub source: String,
    /// Shape in the file, slowest axis first.
    pub stored: Vec<u64>,
    /// Leading-axis ranges to read; empty reads all of it.
    pub ranges: Vec<(usize, usize)>,
    /// Shape in the graph, fastest axis first.
    pub shape: Vec<i64>,
    pub pack: Pack,
    pub fold: Fold,
    /// Swap the two axes of the matrix `shape` describes.
    pub transpose: bool,
}

impl WeightSpec {
    pub fn new(name: impl Into<String>, stored: &[usize], pack: Pack, fold: Fold) -> Self {
        let name = name.into();
        Self {
            source: name.clone(), name,
            stored: stored.iter().map(|&n| n as u64).collect(), ranges: Vec::new(),
            shape: if stored.is_empty() { vec![1] } else { stored.iter().rev().map(|&n| n as i64).collect() },
            pack, fold, transpose: false,
        }
    }

    /// Rows of a table, under a graph name of their own.
    pub fn sliced(name: &str, source: &str, stored: [usize; 2], ranges: Vec<(usize, usize)>, pack: Pack) -> Self {
        let rows: usize = ranges.iter().map(|r| r.1).sum();
        let mut spec = Self::new(name, &stored, pack, Fold::Keep);
        spec.source = source.into();
        spec.shape = vec![stored[1] as i64, rows as i64];
        spec.ranges = ranges;
        spec
    }

    fn ty(&self, half: TensorType) -> TensorType {
        match self.pack { Pack::F32 => TensorType::F32, Pack::Half => half, Pack::Q8 => TensorType::Q8_0 }
    }

    fn elements(&self) -> usize { self.shape.iter().product::<i64>() as usize }

    fn bytes(&self) -> usize {
        let n = self.elements();
        padded(match self.pack { Pack::F32 => n * 4, Pack::Half => n * 2, Pack::Q8 => n / 32 * 34 })
    }

    fn read(&self, source: &dyn WeightSource, half: TensorType) -> Result<Vec<u8>> {
        let rows = self.stored.first().map_or(1, |&n| n as usize);
        let width = self.stored.iter().skip(1).product::<u64>() as usize;
        let whole = [(0, rows)];
        let ranges = if self.ranges.is_empty() { &whole[..] } else { &self.ranges[..] };
        // A transpose needs the whole matrix at once.
        let step = if self.transpose { rows } else { (READ_ELEMENTS / width.max(1)).max(1) };
        let mut out = Vec::with_capacity(self.bytes());
        for &(first, count) in ranges {
            for at in (0..count).step_by(step) {
                let mut values = source.rows_f32(&self.source, first + at, step.min(count - at))?;
                match self.fold {
                    Fold::Keep => {}
                    Fold::AddOne => values.iter_mut().for_each(|v| *v += 1.0),
                    Fold::NegExp => values.iter_mut().for_each(|v| *v = -v.exp()),
                }
                if values.iter().any(|v| !v.is_finite()) {
                    return Err(DiffusionError::model(format!("{}: nonfinite weight", self.source)));
                }
                if self.transpose {
                    let (cols, rows) = (self.shape[1] as usize, self.shape[0] as usize);
                    values = (0..rows * cols).map(|i| values[i % rows * cols + i / rows]).collect();
                }
                self.encode(&values, half, &mut out)?;
            }
        }
        Ok(out)
    }

    fn encode(&self, values: &[f32], half: TensorType, out: &mut Vec<u8>) -> Result<()> {
        let to_f16 = |v: f32| {
            let bits = makepad_ai_loader::quant::f32_to_f16_rn(v);
            if bits & 0x7c00 == 0x7c00 {
                return Err(DiffusionError::model(format!("{} overflows f16", self.source)));
            }
            Ok(bits)
        };
        match self.pack {
            Pack::F32 => out.extend_from_slice(bytes_f32(values)),
            Pack::Half if half == TensorType::F16 => for &v in values { out.extend_from_slice(&to_f16(v)?.to_le_bytes()); },
            Pack::Half => for &v in values {
                out.extend_from_slice(&((crate::yue2_graph::bf16(v).to_bits() >> 16) as u16).to_le_bytes());
            },
            Pack::Q8 => for block in values.chunks_exact(32) {
                let max = block.iter().fold(0.0f32, |m, v| m.max(v.abs()));
                let scale = max / 127.0;
                let inv = if scale == 0.0 { 0.0 } else { 1.0 / scale };
                out.extend_from_slice(&to_f16(scale)?.to_le_bytes());
                out.extend(block.iter().map(|v| (v * inv).round().clamp(-127.0, 127.0) as i8 as u8));
            },
        }
        Ok(())
    }
}

/// Every tensor of a tower's layers. `q8` packs the wide linears; the two
/// 16-row delta net gates always keep their precision.
pub(crate) fn tower_specs(cfg: &Qwen35Config, prefix: &str, q8: bool) -> Vec<WeightSpec> {
    let wide = if q8 { Pack::Q8 } else { Pack::Half };
    let (hidden, width) = (cfg.hidden, cfg.gdn_width());
    let mut specs = Vec::new();
    for i in 0..cfg.layers {
        let p = format!("{prefix}.layers.{i}");
        let mut add = |name: &str, stored: &[usize], pack, fold| specs.push(WeightSpec::new(format!("{p}.{name}"), stored, pack, fold));
        for norm in ["input_layernorm.weight", "post_attention_layernorm.weight"] {
            add(norm, &[hidden], Pack::F32, Fold::AddOne);
        }
        for (name, stored) in [
            ("mlp.gate_proj.weight", [cfg.ff, hidden]), ("mlp.up_proj.weight", [cfg.ff, hidden]),
            ("mlp.down_proj.weight", [hidden, cfg.ff]),
        ] { add(name, &stored, wide, Fold::Keep); }
        if cfg.is_full(i) {
            for (name, stored) in [
                ("self_attn.q_proj.weight", [2 * cfg.attn_width(), hidden]),
                ("self_attn.k_proj.weight", [cfg.kv_width(), hidden]),
                ("self_attn.v_proj.weight", [cfg.kv_width(), hidden]),
                ("self_attn.o_proj.weight", [hidden, cfg.attn_width()]),
            ] { add(name, &stored, wide, Fold::Keep); }
            for norm in ["self_attn.q_norm.weight", "self_attn.k_norm.weight"] {
                add(norm, &[cfg.head_dim], Pack::F32, Fold::AddOne);
            }
        } else {
            for (name, stored, pack) in [
                ("linear_attn.in_proj_qkv.weight", [3 * width, hidden], wide),
                ("linear_attn.in_proj_z.weight", [width, hidden], wide),
                ("linear_attn.out_proj.weight", [hidden, width], wide),
                ("linear_attn.in_proj_a.weight", [cfg.gdn_heads, hidden], Pack::Half),
                ("linear_attn.in_proj_b.weight", [cfg.gdn_heads, hidden], Pack::Half),
            ] { add(name, &stored, pack, Fold::Keep); }
            add("linear_attn.dt_bias", &[cfg.gdn_heads], Pack::F32, Fold::Keep);
            add("linear_attn.A_log", &[cfg.gdn_heads], Pack::F32, Fold::NegExp);
            add("linear_attn.norm.weight", &[cfg.gdn_dim], Pack::F32, Fold::Keep);
            let mut conv = WeightSpec::new(format!("{p}.linear_attn.conv1d.weight"),
                &[3 * width, 1, cfg.conv_kernel], Pack::F32, Fold::Keep);
            conv.shape = vec![cfg.conv_kernel as i64, 3 * width as i64];
            specs.push(conv);
        }
    }
    specs
}

/// Check every spec against the file before anything is read or allocated.
pub(crate) fn validate(source: &dyn WeightSource, specs: &[WeightSpec], label: &str) -> Result<()> {
    let mut wrong = Vec::new();
    for s in specs {
        match source.shape(&s.source) {
            None => wrong.push(format!("{} is missing", s.source)),
            Some(shape) if shape != s.stored => wrong.push(format!("{} is {shape:?}, expected {:?}", s.source, s.stored)),
            _ => {}
        }
        if s.pack == Pack::Q8 && s.shape[0] % 32 != 0 {
            wrong.push(format!("{} has rows of {} values, not whole Q8_0 blocks", s.source, s.shape[0]));
        }
    }
    if wrong.is_empty() { return Ok(()); }
    let total = wrong.len();
    wrong.truncate(6);
    Err(DiffusionError::model(format!("{label}: {total} tensors do not match the model: {}", wrong.join("; "))))
}

/// The half-precision storage a device multiplies natively.
pub(crate) fn half_type(runtime: &DeviceRuntime) -> TensorType {
    match runtime {
        DeviceRuntime::Metal(m) if !m.features().has_bfloat => TensorType::F16,
        _ => TensorType::BF16,
    }
}

/// One device arena: weights first, then the leaves of the graphs over them.
pub(crate) struct Arena {
    pub ctx: Context,
    pub ids: HashMap<String, TensorId>,
    half: TensorType,
    device: GraphDevice,
    specs: Vec<WeightSpec>,
}

impl Arena {
    pub fn load(source: &dyn WeightSource, runtime: &DeviceRuntime, specs: Vec<WeightSpec>, state_bytes: usize, label: &str) -> Result<Self> {
        validate(source, &specs, label)?;
        let (half, device) = (half_type(runtime), runtime.device());
        let bytes: usize = specs.iter().map(WeightSpec::bytes).sum();
        let mut ctx = arena_context(bytes + state_bytes, device);
        let mut ids = HashMap::new();
        for s in &specs {
            let id = ctx.new_named_tensor(&s.name, s.ty(half), s.shape.len(), &s.shape, BufferUsage::Weights).map_err(DiffusionError::model)?;
            // Metal uploads one tensor at a time once its buffers exist.
            if device != GraphDevice::Metal {
                ctx.write_tensor_data(id, &s.read(source, half)?).map_err(DiffusionError::model)?;
            }
            ids.insert(s.name.clone(), id);
        }
        ctx.set_no_alloc(true);
        Ok(Self { ctx, ids, half, device, specs })
    }

    pub fn compile(&mut self, source: &dyn WeightSource, runtime: &DeviceRuntime, graphs: &[(&str, &Graph, &[TensorId])], initial: &[(TensorId, Vec<u8>)]) -> Result<Vec<DeviceGraphSession>> {
        if self.device != GraphDevice::Metal {
            for (id, bytes) in initial { self.ctx.write_tensor_data(*id, bytes).map_err(DiffusionError::model)?; }
        }
        let sessions = compile_family(runtime, &self.ctx, graphs)?;
        if self.device == GraphDevice::Metal {
            for s in &self.specs {
                write_metal_tensor(&sessions[0], &self.ctx, self.ids[&s.name], &s.read(source, self.half)?)?;
            }
            for (id, bytes) in initial { write_metal_tensor(&sessions[0], &self.ctx, *id, bytes)?; }
        }
        Ok(sessions)
    }
}

/// Keys and values of one full-attention layer, head-major `[D, capacity * H]`.
#[derive(Clone, Copy)]
pub(crate) struct KvSlot { pub k: TensorId, pub v: TensorId, pub capacity: usize }

impl KvSlot {
    pub fn new(ctx: &mut Context, cfg: &Qwen35Config, capacity: usize) -> IrResult<Self> {
        let shape = [cfg.head_dim as i64, (capacity * cfg.kv_heads) as i64];
        Ok(Self { k: leaf(ctx, TensorType::F16, &shape)?, v: leaf(ctx, TensorType::F16, &shape)?, capacity })
    }
}

/// Recurrent state of one linear-attention layer. Always f32: a rounded state
/// drifts over a song's thousands of tokens.
#[derive(Clone, Copy)]
pub(crate) struct GdnSlot { pub conv: TensorId, pub ssm: TensorId }

impl GdnSlot {
    pub fn new(ctx: &mut Context, cfg: &Qwen35Config) -> IrResult<Self> {
        Ok(Self {
            conv: leaf(ctx, TensorType::F32, &[cfg.conv_state_len() as i64, 1])?,
            ssm: leaf(ctx, TensorType::F32, &[cfg.ssm_state_len() as i64, 1])?,
        })
    }
}

/// What a full-attention layer reads besides its rows.
#[derive(Clone, Copy)]
pub(crate) struct FullInputs {
    pub pos: TensorId,
    /// Cache rows the new keys go to, one run per KV head.
    pub rows: TensorId,
    pub mask: TensorId,
    /// Keys the attention looks at: a multiple of [`KEY_ALIGN`].
    pub keys: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct LinearInputs {
    pub slot: GdnSlot,
    /// An i32 leaf holding 0: the state's only row.
    pub row: TensorId,
    /// Write the state back for the next block of tokens.
    pub keep: bool,
    /// Row order `n-1..=0` for a layer that scans backwards.
    pub reverse: Option<TensorId>,
}

/// A mixer's output, and the queries it used: `[D, H, n]`, in row order.
pub(crate) struct Mixed { pub out: TensorId, pub q: TensorId }

pub(crate) struct Tower<'a> {
    pub ctx: &'a mut Context,
    pub ids: &'a HashMap<String, TensorId>,
    pub cfg: &'a Qwen35Config,
    pub prefix: &'a str,
}

impl Tower<'_> {
    pub fn id(&self, name: &str) -> IrResult<TensorId> {
        self.ids.get(name).copied().ok_or_else(|| format!("missing graph weight {name}"))
    }

    pub fn linear(&mut self, x: TensorId, name: &str) -> IrResult<TensorId> {
        let w = self.id(&format!("{name}.weight"))?;
        let y = self.ctx.mul_mat(w, x, ACT)?;
        match self.ids.get(&format!("{name}.bias")) {
            Some(&bias) => self.ctx.binary_like_a(Op::Add, y, bias, ACT),
            None => Ok(y),
        }
    }

    pub fn norm(&mut self, x: TensorId, name: &str) -> IrResult<TensorId> {
        let w = self.id(&format!("{name}.weight"))?;
        let x = self.ctx.rms_norm_eps(x, self.cfg.eps, ACT)?;
        self.ctx.binary_like_a(Op::Mul, x, w, ACT)
    }

    pub fn input_norm(&mut self, x: TensorId, layer: usize) -> IrResult<TensorId> {
        let name = format!("{}.layers.{layer}.input_layernorm", self.prefix);
        self.norm(x, &name)
    }

    /// Residual, second norm and SwiGLU.
    pub fn close(&mut self, x: TensorId, mixed: TensorId, layer: usize) -> IrResult<TensorId> {
        let p = format!("{}.layers.{layer}", self.prefix);
        let x = self.ctx.binary_like_a(Op::Add, x, mixed, ACT)?;
        let y = self.norm(x, &format!("{p}.post_attention_layernorm"))?;
        let gate = self.linear(y, &format!("{p}.mlp.gate_proj"))?;
        let up = self.linear(y, &format!("{p}.mlp.up_proj"))?;
        let y = self.ctx.glu_split(gate, up, GluOp::Swiglu, ACT)?;
        let y = self.linear(y, &format!("{p}.mlp.down_proj"))?;
        self.ctx.binary_like_a(Op::Add, x, y, ACT)
    }

    /// Gated full attention over `n` normed rows.
    pub fn full(&mut self, x: TensorId, layer: usize, n: usize, slot: KvSlot, io: FullInputs) -> IrResult<Mixed> {
        let p = format!("{}.layers.{layer}.self_attn", self.prefix);
        let (d, heads, kv_heads) = (self.cfg.head_dim, self.cfg.heads, self.cfg.kv_heads);
        // Each head's row is its query followed by its output gate.
        let qg = self.linear(x, &format!("{p}.q_proj"))?;
        let mut part = |at: usize| -> IrResult<TensorId> {
            let v = self.ctx.view_3d(qg, d as i64, heads as i64, n as i64, 2 * d * 4, 2 * d * heads * 4, at * 4)?;
            self.ctx.cont(v)
        };
        let q = part(0)?;
        let gate = part(d)?;
        let gate = self.ctx.unary(gate, UnaryOp::Sigmoid, ACT)?;
        let q = self.rope(q, &format!("{p}.q_norm"), io.pos)?;
        let k = self.linear(x, &format!("{p}.k_proj"))?;
        let k = self.ctx.reshape(k, &[d as i64, kv_heads as i64, n as i64])?;
        let k = self.rope(k, &format!("{p}.k_norm"), io.pos)?;
        let v = self.linear(x, &format!("{p}.v_proj"))?;
        let v = self.ctx.reshape(v, &[d as i64, kv_heads as i64, n as i64])?;
        // The views keep their dependency on the write, so attention cannot
        // move before it.
        let mut cached = |cache: TensorId, x: TensorId| -> IrResult<TensorId> {
            let x = self.ctx.permute(x, [0, 2, 1, 3])?;
            let x = self.ctx.cont(x)?;
            let x = self.ctx.reshape(x, &[d as i64, (n * kv_heads) as i64])?;
            let x = self.ctx.set_rows(cache, x, io.rows, BufferUsage::State)?;
            self.ctx.view_3d(x, d as i64, io.keys as i64, kv_heads as i64, d * 2, slot.capacity * d * 2, 0)
        };
        let k = cached(slot.k, k)?;
        let v = cached(slot.v, v)?;
        let heads_first = self.ctx.permute(q, [0, 2, 1, 3])?;
        let y = self.ctx.flash_attn_ext(heads_first, k, v, Some(io.mask), 1.0 / (d as f32).sqrt(), 0.0, 0.0, ACT)?;
        let y = self.ctx.reshape(y, &[d as i64, heads as i64, n as i64])?;
        let y = self.ctx.binary_like_a(Op::Mul, y, gate, ACT)?;
        let y = self.ctx.reshape(y, &[(d * heads) as i64, n as i64])?;
        Ok(Mixed { out: self.linear(y, &format!("{p}.o_proj"))?, q })
    }

    fn rope(&mut self, x: TensorId, norm: &str, pos: TensorId) -> IrResult<TensorId> {
        let x = self.norm(x, norm)?;
        self.ctx.rope_ext(x, pos, None, self.cfg.rope_dims as i32, GGML_ROPE_TYPE_NEOX, 0,
            self.cfg.rope_theta, 1.0, 0.0, 1.0, 0.0, 0.0, ACT)
    }

    /// Gated delta net over `n` normed rows. A kept state is written by nodes
    /// nothing downstream reads, so they are expanded into `graph` here.
    pub fn delta(&mut self, graph: &mut Graph, x: TensorId, layer: usize, n: usize, io: LinearInputs) -> IrResult<Mixed> {
        let p = format!("{}.layers.{layer}.linear_attn", self.prefix);
        let (d, heads, width) = (self.cfg.gdn_dim, self.cfg.gdn_heads, self.cfg.gdn_width());
        let (di, hi, ni) = (d as i64, heads as i64, n as i64);
        let qkv_width = 3 * width;
        let prefix = self.cfg.conv_kernel - 1;
        let x = match io.reverse { Some(order) => self.ctx.get_rows(x, order, ACT)?, None => x };

        let qkv = self.linear(x, &format!("{p}.in_proj_qkv"))?;
        let qkv = self.ctx.reshape(qkv, &[qkv_width as i64, ni, 1])?;
        let qkv = self.ctx.transpose(qkv)?;
        let conv = self.ctx.get_rows(io.slot.conv, io.row, BufferUsage::State)?;
        let conv = self.ctx.view_3d(conv, prefix as i64, qkv_width as i64, 1, prefix * 4, prefix * qkv_width * 4, 0)?;
        let input = self.ctx.concat(conv, qkv, 0, ACT)?;
        if io.keep {
            let row = (prefix + n) * 4;
            let tail = self.ctx.view_3d(input, prefix as i64, qkv_width as i64, 1, row, row * qkv_width, n * 4)?;
            let tail = self.ctx.cont_2d(tail, (prefix * qkv_width) as i64, 1)?;
            let kept = self.ctx.set_rows(io.slot.conv, tail, io.row, BufferUsage::State)?;
            graph.build_forward_expand(self.ctx, kept)?;
        }
        let kernel = self.id(&format!("{p}.conv1d.weight"))?;
        let mixed = self.ctx.ssm_conv(input, kernel, ACT)?;
        let mixed = self.ctx.unary(mixed, UnaryOp::Silu, ACT)?;
        let mut part = |i: usize| self.ctx.view_4d(mixed, di, hi, ni, 1, d * 4, qkv_width * 4, qkv_width * n * 4, i * width * 4);
        let (q, k, v) = (part(0)?, part(1)?, part(2)?);
        let unit_q = self.ctx.l2_norm_eps(q, self.cfg.eps, ACT)?;
        let unit_k = self.ctx.l2_norm_eps(k, self.cfg.eps, ACT)?;

        let beta = self.linear(x, &format!("{p}.in_proj_b"))?;
        let beta = self.ctx.unary(beta, UnaryOp::Sigmoid, ACT)?;
        let beta = self.ctx.reshape(beta, &[1, hi, ni, 1])?;
        let alpha = self.linear(x, &format!("{p}.in_proj_a"))?;
        let bias = self.id(&format!("{p}.dt_bias"))?;
        let alpha = self.ctx.binary_like_a(Op::Add, alpha, bias, ACT)?;
        let alpha = self.ctx.unary(alpha, UnaryOp::SoftPlus, ACT)?;
        let decay = self.id(&format!("{p}.A_log"))?;
        let gate = self.ctx.binary_like_a(Op::Mul, alpha, decay, ACT)?;
        let gate = self.ctx.reshape(gate, &[1, hi, ni, 1])?;

        let state_len = self.cfg.ssm_state_len();
        let state = self.ctx.get_rows(io.slot.ssm, io.row, BufferUsage::State)?;
        let state = self.ctx.view_4d(state, di, di, hi, 1, d * 4, d * d * 4, state_len * 4, 0)?;
        // The op scales its queries by 1/sqrt(d) itself. Its output is the
        // rows followed by the final state.
        let scan = self.ctx.gated_delta_net(unit_q, unit_k, v, gate, beta, state, ACT)?;
        if io.keep {
            let last = self.ctx.view_2d(scan, state_len as i64, 1, state_len * 4, width * n * 4)?;
            let kept = self.ctx.set_rows(io.slot.ssm, last, io.row, BufferUsage::State)?;
            graph.build_forward_expand(self.ctx, kept)?;
        }
        let y = self.ctx.view_4d(scan, di, hi, ni, 1, d * 4, width * 4, width * n * 4, 0)?;
        let y = self.norm(y, &format!("{p}.norm"))?;
        let z = self.linear(x, &format!("{p}.in_proj_z"))?;
        let z = self.ctx.unary(z, UnaryOp::Silu, ACT)?;
        let z = self.ctx.reshape(z, &[di, hi, ni, 1])?;
        let y = self.ctx.binary_like_a(Op::Mul, y, z, ACT)?;
        let y = self.ctx.reshape(y, &[width as i64, ni])?;
        let out = self.linear(y, &format!("{p}.out_proj"))?;
        let Some(order) = io.reverse else { return Ok(Mixed { out, q }) };
        // Reversing twice is the identity, so one order serves both ways.
        let out = self.ctx.get_rows(out, order, ACT)?;
        let q = self.ctx.cont_2d(q, width as i64, ni)?;
        let q = self.ctx.get_rows(q, order, ACT)?;
        Ok(Mixed { out, q: self.ctx.reshape(q, &[di, hi, ni])? })
    }
}

/// Cache rows for `n` tokens from `start`: head-major runs of `capacity`.
pub(crate) fn cache_rows(cfg: &Qwen35Config, start: usize, n: usize, capacity: usize) -> Vec<i32> {
    (0..cfg.kv_heads).flat_map(|h| (start..start + n).map(move |p| (h * capacity + p) as i32)).collect()
}

/// An f16 `0 / -inf` mask of `[keys, rows]`, padded to eight rows. Row `q`
/// sees the first `visible(q)` keys.
pub(crate) fn mask_f16(rows: usize, keys: usize, visible: impl Fn(usize) -> usize) -> Vec<u8> {
    const HIDDEN: [u8; 2] = 0xfc00u16.to_le_bytes();
    let mut mask = vec![0u8; keys * rows.div_ceil(8) * 8 * 2];
    for (q, row) in mask.chunks_exact_mut(keys * 2).enumerate() {
        let seen = if q < rows { visible(q).min(keys) } else { 0 };
        for b in row[seen * 2..].chunks_exact_mut(2) { b.copy_from_slice(&HIDDEN); }
    }
    mask
}

pub(crate) fn mask_leaf(ctx: &mut Context, rows: usize, keys: usize) -> IrResult<TensorId> {
    leaf(ctx, TensorType::F16, &[keys as i64, (rows.div_ceil(8) * 8) as i64])
}

pub(crate) fn mask_bytes(rows: usize, keys: usize) -> usize { padded(keys * rows.div_ceil(8) * 8 * 2) }

pub(crate) fn bytes_i32(values: &[i32]) -> &[u8] {
    // SAFETY: i32 has no padding and the length covers exactly the slice.
    unsafe { std::slice::from_raw_parts(values.as_ptr().cast(), std::mem::size_of_val(values)) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::yue2_graph::bf16;

    /// Whether this build has a device to run graphs on. Only one without CUDA
    /// kernels, off macOS, may lack it; anywhere else a device that does not
    /// start is a failure.
    pub(crate) fn device() -> bool {
        let Err(e) = DeviceRuntime::new() else { return true };
        let e = e.to_string();
        assert!(!cfg!(target_os = "macos") && e.contains("is not compiled into this build"), "the graph device did not start: {e}");
        eprintln!("no graph device in this build, nothing to run: {e}");
        false
    }

    /// Relative RMS distance. Half-precision weights and activations leave under
    /// a percent and Q8 about two; a wrong graph leaves six and up.
    pub(crate) fn close_to(got: &[f32], want: &[f32], most: f32) {
        assert_eq!(got.len(), want.len());
        let sum = |f: &dyn Fn(f32, f32) -> f32| got.iter().zip(want).map(|(&a, &b)| f(a, b) as f64).sum::<f64>();
        let off = (sum(&|a, b| (a - b) * (a - b)) / sum(&|_, b| b * b)).sqrt();
        assert!(off < most as f64, "relative distance {off}");
    }

    /// A made-up checkpoint. Values come from each tensor's name and index,
    /// so a table can be as long as the real one without being stored.
    #[derive(Default)]
    pub(crate) struct FakeWeights { pub(crate) tensors: HashMap<String, (Vec<u64>, f32, f32)> }

    impl FakeWeights {
        fn add(&mut self, name: &str, shape: &[u64], mean: f32, spread: f32) { self.tensors.insert(name.into(), (shape.to_vec(), mean, spread)); }

        pub fn table(&mut self, name: &str, shape: &[usize]) { self.add(name, &shape.iter().map(|&n| n as u64).collect::<Vec<_>>(), 0.0, 1.0); }

        pub fn fill(&mut self, specs: &[WeightSpec]) {
            for s in specs {
                let (mean, spread) = match s.stored.len() {
                    0 => (0.8, 0.1),
                    1 if s.name.ends_with("linear_attn.norm.weight") => (1.0, 0.5),
                    1 => (0.0, 0.5),
                    _ if s.name.contains("conv1d") || s.name.contains("refiner") || s.name.ends_with("null_token") => (0.0, 1.0),
                    // Uniform values with the variance of an ordinary init.
                    _ => (0.0, (3.0 / s.stored[1] as f32).sqrt()),
                };
                self.add(&s.source, &s.stored, mean, spread);
            }
        }
    }

    impl WeightSource for FakeWeights {
        fn shape(&self, name: &str) -> Option<Vec<u64>> { self.tensors.get(name).map(|t| t.0.clone()) }

        fn rows_f32(&self, name: &str, first: usize, count: usize) -> Result<Vec<f32>> {
            let (shape, mean, spread) = self.tensors.get(name).ok_or_else(|| DiffusionError::model(format!("no fake {name}")))?;
            let width = shape.iter().skip(1).product::<u64>() as usize;
            assert!(first + count <= shape.first().map_or(1, |&n| n as usize), "{name} {first}+{count}");
            let seed = name.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
            Ok((first * width..(first + count) * width).map(|i| {
                let mut z = seed.wrapping_add((i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                bf16(mean + spread * (((z ^ (z >> 31)) >> 40) as f32 / 8_388_608.0 - 1.0))
            }).collect())
        }
    }

    fn silu(v: f32) -> f32 { v / (1.0 + (-v).exp()) }
    fn sigmoid(v: f32) -> f32 { 1.0 / (1.0 + (-v).exp()) }

    /// The hybrid block in plain f32 loops over whole sequences, from the
    /// model's equations and the file's own tensors.
    pub(crate) struct Reference<'a> { pub source: &'a dyn WeightSource, pub cfg: &'a Qwen35Config, pub prefix: &'a str }

    impl Reference<'_> {
        fn all(&self, name: &str) -> Vec<f32> {
            let rows = self.source.shape(name).unwrap_or_else(|| panic!("{name}")).first().map_or(1, |&n| n as usize);
            self.source.rows_f32(name, 0, rows).unwrap()
        }

        pub fn linear(&self, x: &[f32], name: &str) -> Vec<f32> {
            let shape = self.source.shape(&format!("{name}.weight")).unwrap();
            let (w, input) = (self.all(&format!("{name}.weight")), shape[1] as usize);
            let bias = self.source.shape(&format!("{name}.bias")).map(|_| self.all(&format!("{name}.bias")));
            x.chunks_exact(input).flat_map(|x| w.chunks_exact(input).enumerate().map(|(i, w)| {
                // Eight lanes, so the compiler can vectorize the sum.
                let mut lanes = [0.0f32; 8];
                for (x, w) in x.chunks_exact(8).zip(w.chunks_exact(8)) { for i in 0..8 { lanes[i] += x[i] * w[i]; } }
                lanes.iter().sum::<f32>() + bias.as_ref().map_or(0.0, |b| b[i])
            }).collect::<Vec<_>>()).collect()
        }

        pub fn norm(&self, x: &[f32], name: &str, centred: bool) -> Vec<f32> {
            let w = self.all(&format!("{name}.weight"));
            x.chunks_exact(w.len()).flat_map(|row| {
                let scale = 1.0 / (row.iter().map(|v| v * v).sum::<f32>() / w.len() as f32 + self.cfg.eps).sqrt();
                row.iter().zip(&w).map(|(v, w)| v * scale * if centred { 1.0 + w } else { *w }).collect::<Vec<_>>()
            }).collect()
        }

        fn rope(&self, x: &mut [f32], heads: usize) {
            let (d, half) = (self.cfg.head_dim, self.cfg.rope_dims / 2);
            for (i, x) in x.chunks_exact_mut(d).enumerate() {
                for j in 0..half {
                    let angle = (i / heads) as f32 * self.cfg.rope_theta.powf(-(j as f32) / half as f32);
                    let (a, b) = (x[j], x[j + half]);
                    (x[j], x[j + half]) = (a * angle.cos() - b * angle.sin(), a * angle.sin() + b * angle.cos());
                }
            }
        }

        /// Input norm and mixer: the output, and the queries it used.
        pub fn mix(&self, x: &[f32], layer: usize, visible: &dyn Fn(usize, usize) -> bool, reverse: bool) -> (Vec<f32>, Vec<f32>) {
            let p = format!("{}.layers.{layer}", self.prefix);
            let x = self.norm(x, &format!("{p}.input_layernorm"), true);
            if self.cfg.is_full(layer) { return self.full(&x, &format!("{p}.self_attn"), visible); }
            let flip = |x: Vec<f32>, width: usize| if reverse { x.chunks_exact(width).rev().flatten().copied().collect() } else { x };
            let (out, q) = self.delta(&flip(x, self.cfg.hidden), &format!("{p}.linear_attn"));
            (flip(out, self.cfg.hidden), flip(q, self.cfg.gdn_width()))
        }

        fn full(&self, x: &[f32], p: &str, visible: &dyn Fn(usize, usize) -> bool) -> (Vec<f32>, Vec<f32>) {
            let (d, heads, kv, n) = (self.cfg.head_dim, self.cfg.heads, self.cfg.kv_heads, x.len() / self.cfg.hidden);
            let qg = self.linear(x, &format!("{p}.q_proj"));
            let part = |at: usize| qg.chunks_exact(2 * d).flat_map(|h| h[at..at + d].to_vec()).collect::<Vec<f32>>();
            let mut q = self.norm(&part(0), &format!("{p}.q_norm"), true);
            let mut k = self.norm(&self.linear(x, &format!("{p}.k_proj")), &format!("{p}.k_norm"), true);
            let v = self.linear(x, &format!("{p}.v_proj"));
            self.rope(&mut q, heads);
            self.rope(&mut k, kv);
            let mut y = vec![0.0; q.len()];
            for row in 0..n { for h in 0..heads {
                let q = &q[(row * heads + h) * d..][..d];
                let at = |key: usize| (key * kv + h * kv / heads) * d;
                let scores: Vec<(usize, f32)> = (0..n).filter(|&key| visible(row, key))
                    .map(|key| (key, q.iter().zip(&k[at(key)..]).map(|(a, b)| a * b).sum::<f32>() / (d as f32).sqrt())).collect();
                let most = scores.iter().map(|s| s.1).fold(f32::MIN, f32::max);
                let total: f32 = scores.iter().map(|s| (s.1 - most).exp()).sum();
                for (key, s) in scores {
                    let w = (s - most).exp() / total;
                    for j in 0..d { y[(row * heads + h) * d + j] += w * v[at(key) + j]; }
                }
            } }
            for (y, g) in y.iter_mut().zip(part(d)) { *y *= sigmoid(g); }
            (self.linear(&y, &format!("{p}.o_proj")), q)
        }

        fn delta(&self, x: &[f32], p: &str) -> (Vec<f32>, Vec<f32>) {
            let (d, heads, width, n) = (self.cfg.gdn_dim, self.cfg.gdn_heads, self.cfg.gdn_width(), x.len() / self.cfg.hidden);
            let (input, kernel, taps) = (self.linear(x, &format!("{p}.in_proj_qkv")), self.all(&format!("{p}.conv1d.weight")), self.cfg.conv_kernel);
            let mixed: Vec<f32> = (0..n * 3 * width).map(|i| {
                let (row, c) = (i / (3 * width), i % (3 * width));
                silu((0..taps).filter(|t| row + t + 1 >= taps).map(|t| kernel[c * taps + t] * input[(row + t + 1 - taps) * 3 * width + c]).sum())
            }).collect();
            let (a, b) = (self.linear(x, &format!("{p}.in_proj_a")), self.linear(x, &format!("{p}.in_proj_b")));
            let (bias, decay) = (self.all(&format!("{p}.dt_bias")), self.all(&format!("{p}.A_log")));
            let unit = |v: &[f32]| { let n = v.iter().map(|v| v * v).sum::<f32>().sqrt().max(self.cfg.eps); v.iter().map(|v| v / n).collect::<Vec<f32>>() };
            let mut y = vec![0.0; n * width];
            for h in 0..heads {
                let mut state = vec![0.0f32; d * d];
                for row in 0..n {
                    let at = |part: usize| &mixed[(row * 3 + part) * width + h * d..][..d];
                    let (q, k, v) = (unit(at(0)), unit(at(1)), at(2));
                    let keep = (-decay[h].exp() * (a[row * heads + h] + bias[h]).exp().ln_1p()).exp();
                    state.iter_mut().for_each(|s| *s *= keep);
                    let recall = |k: &[f32], state: &[f32]| {
                        let mut out = vec![0.0f32; d];
                        for (k, s) in k.iter().zip(state.chunks_exact(d)) { for (o, s) in out.iter_mut().zip(s) { *o += k * s; } }
                        out
                    };
                    let old = recall(&k, &state);
                    let write = sigmoid(b[row * heads + h]);
                    for (k, s) in k.iter().zip(state.chunks_exact_mut(d)) { for j in 0..d { s[j] += k * write * (v[j] - old[j]); } }
                    for (y, r) in y[row * width + h * d..].iter_mut().zip(recall(&q, &state)) { *y = r / (d as f32).sqrt(); }
                }
            }
            let mut y = self.norm(&y, &format!("{p}.norm"), false);
            for (y, z) in y.iter_mut().zip(self.linear(x, &format!("{p}.in_proj_z"))) { *y *= silu(z); }
            let q = mixed.chunks_exact(3 * width).flat_map(|m| m[..width].to_vec()).collect();
            (self.linear(&y, &format!("{p}.out_proj")), q)
        }

        /// Residual, second norm and SwiGLU.
        pub fn close(&self, x: &[f32], mixed: &[f32], layer: usize) -> Vec<f32> {
            let p = format!("{}.layers.{layer}", self.prefix);
            let mut x: Vec<f32> = x.iter().zip(mixed).map(|(a, b)| a + b).collect();
            let y = self.norm(&x, &format!("{p}.post_attention_layernorm"), true);
            let up = self.linear(&y, &format!("{p}.mlp.up_proj"));
            let y: Vec<f32> = self.linear(&y, &format!("{p}.mlp.gate_proj")).iter().zip(up).map(|(g, u)| silu(*g) * u).collect();
            for (x, y) in x.iter_mut().zip(self.linear(&y, &format!("{p}.mlp.down_proj"))) { *x += y; }
            x
        }
    }

    #[test]
    fn weights_fold_slice_and_transpose() {
        struct Rows;
        impl WeightSource for Rows {
            fn shape(&self, _: &str) -> Option<Vec<u64>> { Some(vec![3, 2]) }
            fn rows_f32(&self, _: &str, first: usize, count: usize) -> Result<Vec<f32>> { Ok((first * 2..(first + count) * 2).map(|v| v as f32).collect()) }
        }
        let read = |spec: &WeightSpec| crate::yue2_graph::read_output(&spec.read(&Rows, TensorType::BF16).unwrap());
        let spec = |fold| WeightSpec::new("w", &[3, 2], Pack::F32, fold);
        assert_eq!(read(&spec(Fold::AddOne)), [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        assert_eq!(read(&spec(Fold::NegExp))[1], -1f32.exp());
        assert_eq!(read(&WeightSpec::sliced("s", "w", [3, 2], vec![(2, 1), (0, 1)], Pack::F32)), [4.0, 5.0, 0.0, 1.0]);
        let mut turned = spec(Fold::Keep);
        (turned.shape, turned.transpose) = (vec![3, 2], true);
        assert_eq!(read(&turned), [0.0, 2.0, 4.0, 1.0, 3.0, 5.0]);
        validate(&Rows, &[turned], "test").unwrap();
        assert!(validate(&Rows, &[WeightSpec::new("w", &[2, 3], Pack::F32, Fold::Keep)], "test").is_err());

        // Which norms are zero-centred is the release's, not a pattern.
        let specs = tower_specs(&Qwen35Config::LARGE, "t", true);
        for s in &specs {
            let centred = ["input_layernorm.weight", "post_attention_layernorm.weight", "q_norm.weight", "k_norm.weight"].iter().any(|n| s.name.ends_with(n));
            assert_eq!(s.fold == Fold::AddOne, centred, "{}", s.name);
            assert_eq!(s.fold == Fold::NegExp, s.name.ends_with("A_log"));
        }
        assert_eq!(specs.len(), 6 * 11 + 18 * 14);
    }

    #[test]
    fn q8_blocks_round_to_their_scale() {
        let spec = WeightSpec::new("w", &[1, 32], Pack::Q8, Fold::Keep);
        let values: Vec<f32> = (0..32).map(|i| i as f32 - 16.0).collect();
        let mut out = Vec::new();
        spec.encode(&values, TensorType::BF16, &mut out).unwrap();
        assert_eq!(out.len(), 34);
        assert_eq!((out[2] as i8, out[2 + 16] as i8, out[2 + 24] as i8), (-127, 0, 64));
        out.clear();
        spec.encode(&[0.0; 32], TensorType::BF16, &mut out).unwrap();
        assert_eq!(out, [0; 34]);
    }

    #[test]
    fn masks_and_cache_rows() {
        let mask = mask_f16(3, 4, |q| q + 1);
        let hidden: Vec<bool> = mask.chunks_exact(2).map(|b| b == [0, 0xfc]).collect();
        assert_eq!(hidden[..12], [false, true, true, true, false, false, true, true, false, false, false, true]);
        assert!(hidden.len() == 32 && hidden[12..].iter().all(|&h| h));
        assert_eq!(cache_rows(&Qwen35Config::LARGE, 5, 2, 100), [5, 6, 105, 106]);
    }
}
