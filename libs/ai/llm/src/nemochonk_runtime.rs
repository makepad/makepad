//! Stage-local NemoChonk execution. The same schedule runs on both accelerators.
#![forbid(unsafe_code)]

use crate::{GgufTensorInfo, LlamaError, LlamaModel, LoadedGgufWeights, NemoChonkConfig, Result};
use std::ops::Range;

pub(crate) type Id = usize;

#[derive(Debug)]
pub(crate) enum Buffer {
    Weight(GgufTensorInfo),
    Scratch(usize), // bytes, shared across slots
    State(usize), // bytes per slot, zero initialized
    Cache(usize), // bytes per position per slot
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Op {
    Read { read: Id, norm: Id, dst: Id },
    Write { mix: Id, write: Id, y: Id },
    Mat { w: Id, x: Id, dst: Id },
    MatId { w: Id, x: Id, ids: Id, dst: Id, broadcast: bool },
    Act { x: Id, n: usize },
    Add { x: Id, y: Id, n: usize }, // x += y
    Route { logits: Id, bias: Id, ids: Id, weights: Id },
    ReduceRms { x: Id, weights: Id, norm: Id, dst: Id },
    LayerNorm { x: Id, norm: Id, bias: Id, dst: Id, n: usize },
    Gdp { q: Id, k: Id, v: Id, beta: Id, alpha: Id, gate: Id, kernel: Id, a: Id,
        bias: Id, norm: Id, history: Id, memory: Id, tmp: Id, dst: Id },
    Dsa { q: Id, k: Id, v: Id, iq: Id, ik: Id, iw: Id, keys: Id, values: Id,
        indices: Id, scores: Id, selected: Id, dst: Id },
}

pub(crate) struct Schedule {
    pub c: NemoChonkConfig,
    pub buffers: Vec<Buffer>,
    pub ops: Vec<Op>,
    pub streams: Id,
    pub output: Id,
    pub context: usize,
    pub slots: usize,
}

pub(crate) trait Device {
    fn run(&mut self, slot: usize, pos: usize, streams: &[f32]) -> Result<Vec<f32>>;
    fn prefill(&mut self, slot: usize, pos: usize, streams: &[f32]) -> Result<Vec<f32>>;
    fn read(&self, slot: usize, id: Id, bytes: usize) -> Result<Vec<u8>>;
    fn write(&mut self, slot: usize, id: Id, bytes: &[u8]) -> Result<()>;
    fn name(&self) -> String;
}

use crate::{ExecBackendKind, GgufWeightLayout, NemoChonkBlockKind, NemoChonkCpuOracle, TensorType};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

impl Schedule {
    #[cfg(any(makepad_llama_cuda_kernels, target_os = "macos", target_os = "ios"))]
    pub fn body_len(&self) -> usize {
        if self.output == self.streams { return self.ops.len(); }
        debug_assert!(matches!(self.ops.as_slice(), [.., Op::Read { .. }, Op::Mat { .. }]));
        self.ops.len() - 2
    }

    pub fn tensor(&self, id: Id) -> &GgufTensorInfo {
        let Buffer::Weight(t) = &self.buffers[id] else { unreachable!() };
        t
    }

    pub fn weight<'a>(&self, weights: &'a LoadedGgufWeights, id: Id) -> Result<Cow<'a, [u8]>> {
        let t = self.tensor(id);
        let src = weights.require_tensor_id(&t.name)?;
        let bytes = weights.ctx.tensor_data(src).map_err(LlamaError::format)?;
        if bytes.len() == t.size_bytes as usize {
            return Ok(Cow::Borrowed(bytes));
        }
        let values = weights.ctx.tensor_rows_f32(src, 0..t.dimensions[1] as usize)
            .map_err(LlamaError::format)?;
        Ok(Cow::Owned(values.into_iter().flat_map(f32::to_ne_bytes).collect()))
    }

    fn build(model: &LlamaModel, layers: Range<usize>, context: usize, slots: usize) -> Result<Self> {
        let c = model.require_nemochonk()?;
        if layers.is_empty() || layers.end > c.block_count || slots == 0
            || context == 0 || context > c.context_length || context > i32::MAX as usize
        {
            return Err(LlamaError::format("invalid NemoChonk stage, slot count or context"));
        }
        if c.ssm_state_size != 128 || c.ssm_inner_size != c.ssm_group_count * 64
            || c.key_length != 256 || c.value_length != 256 || c.indexer_key_length != 128
        {
            return Err(LlamaError::unsupported("NemoChonk requires GDP 128x64 and DSA 256/128"));
        }
        let inv = model.nemochonk_tensors()?.inventory;
        let mut plan = Self {
            c: c.clone(), slots, context, streams: 0, output: 0,
            buffers: vec![Buffer::Scratch(3 * c.embedding_length * 4)], ops: Vec::new(),
        };
        let mut scratch = Vec::new();
        let head = layers.end == c.block_count;
        for i in layers {
            let mut b = Block { plan: &mut plan, tensors: &inv.layers[i].tensors, scratch: &mut scratch, used: 0 };
            b.block(c, i)?;
        }
        if head {
            let mut b = Block { plan: &mut plan, tensors: &inv.globals, scratch: &mut scratch, used: 0 };
            let x = b.read("hc_head_read", "output_norm");
            b.plan.output = b.mat("output", x);
        }
        Ok(plan)
    }

    fn memory(&self) -> Result<crate::SessionMemoryPlan> {
        let mut m = crate::SessionMemoryPlan {
            model_max_context: self.c.context_length as u32, weights: 0, state: 0,
            activations_base: 0, runtime_scratch: 0, attention_kv_per_token: 0,
            mask_bytes_per_token: 0, lanes: self.slots as u32,
        };
        for buf in &self.buffers {
            match buf {
                Buffer::Weight(t) => m.weights += t.size_bytes as usize,
                Buffer::Scratch(n) => m.activations_base += n,
                Buffer::State(n) => m.state += n,
                Buffer::Cache(n) => m.attention_kv_per_token += n,
            }
        }
        m.state = m.state.checked_mul(self.slots)
            .ok_or_else(|| LlamaError::format("NemoChonk recurrent state size overflow"))?;
        m.attention_kv_per_token.checked_mul(self.context).and_then(|n| n.checked_mul(self.slots))
            .ok_or_else(|| LlamaError::format("NemoChonk KV size overflow"))?;
        Ok(m)
    }
}

// Scratch lifetimes end at the wide-residual write. Reuse the same buffers
// across layers, including the context-sized indexer score vector.
struct Block<'a> {
    plan: &'a mut Schedule,
    tensors: &'a BTreeMap<String, GgufTensorInfo>,
    scratch: &'a mut Vec<Id>,
    used: usize,
}

impl Block<'_> {
    fn alloc(&mut self, buf: Buffer) -> Id {
        let id = self.plan.buffers.len();
        self.plan.buffers.push(buf);
        id
    }

    fn tmp(&mut self, n: usize) -> Id {
        let index = self.used;
        self.used += 1;
        if let Some(&id) = self.scratch.get(index) {
            let Buffer::Scratch(bytes) = &mut self.plan.buffers[id] else { unreachable!() };
            *bytes = (*bytes).max(4 * n);
            return id;
        }
        let id = self.alloc(Buffer::Scratch(4 * n));
        self.scratch.push(id);
        id
    }

    fn weight(&mut self, key: &str) -> Id {
        let mut t = self.tensors[key].clone();
        if matches!(key, "hc_attn_mix" | "hc_ffn_mix" | "indexer.proj" | "ssm_conv1d") {
            t.tensor_type = TensorType::F32;
            t.size_bytes = 4 * t.dimensions.iter().product::<u64>();
        }
        self.alloc(Buffer::Weight(t))
    }

    fn read(&mut self, read: &str, norm: &str) -> Id {
        let read = self.weight(read);
        let norm = self.weight(norm);
        let dst = self.tmp(self.plan.c.embedding_length);
        self.plan.ops.push(Op::Read { read, norm, dst });
        dst
    }

    fn write(&mut self, mix: &str, write: &str, y: Id) {
        let mix = self.weight(mix);
        let write = self.weight(write);
        self.plan.ops.push(Op::Write { mix, write, y });
    }

    fn mat(&mut self, key: &str, x: Id) -> Id {
        let w = self.weight(key);
        let dst = self.tmp(self.plan.tensor(w).dimensions[1] as usize);
        self.plan.ops.push(Op::Mat { w, x, dst });
        dst
    }

    fn experts(&mut self, key: &str, x: Id, ids: Id, broadcast: bool) -> Id {
        let w = self.weight(key);
        let dst = self.tmp(self.plan.tensor(w).dimensions[1] as usize * self.plan.c.expert_used_count);
        self.plan.ops.push(Op::MatId { w, x, ids, dst, broadcast });
        dst
    }

    fn routed(&mut self, c: &NemoChonkConfig, f: usize) -> Id {
        let x = self.read("hc_moe_read", "ffn_pre_exp_norm");
        let logits = self.mat("ffn_gate_inp", x);
        let bias = self.weight("exp_probs_b.bias");
        let ids = self.tmp(c.expert_used_count);
        let weights = self.tmp(c.expert_used_count);
        self.plan.ops.push(Op::Route { logits, bias, ids, weights });
        let latent = self.mat("ffn_latent_down", x);
        let h = self.experts("ffn_up_exps", latent, ids, true);
        self.plan.ops.push(Op::Act { x: h, n: c.expert_used_count * f });
        let x = self.experts("ffn_down_exps", h, ids, false);
        let norm = self.weight("ffn_routed_norm");
        let dst = self.tmp(c.moe_latent_size);
        self.plan.ops.push(Op::ReduceRms { x, weights, norm, dst });
        self.mat("ffn_latent_up", dst)
    }

    fn norm(&mut self, x: Id, norm: &str, bias: &str, n: usize) -> Id {
        let norm = self.weight(norm);
        let bias = self.weight(bias);
        let dst = self.tmp(n);
        self.plan.ops.push(Op::LayerNorm { x, norm, bias, dst, n });
        dst
    }

    fn block(&mut self, c: &NemoChonkConfig, i: usize) -> Result<()> {
        let kind = c.block_kind(i)?;
        let f = c.expert_feed_forward_length[i];
        let routed = kind.has_moe().then(|| self.routed(c, f));
        let x = self.read("hc_attn_read", "attn_norm");
        let q = self.mat("attn_q", x);
        let k = self.mat("attn_k", x);
        let v = self.mat("attn_v", x);
        let mixed = if kind == NemoChonkBlockKind::DsaMoe {
            let ik = self.mat("indexer.attn_k", x);
            let ik = self.norm(ik, "indexer.k_norm", "indexer.k_norm.bias", c.indexer_key_length);
            let input = self.norm(x, "indexer.q_norm", "indexer.q_norm.bias", c.embedding_length);
            let iq = self.mat("indexer.attn_q_b", input);
            let iw = self.mat("indexer.proj", x);
            let keys = self.alloc(Buffer::Cache(2 * c.key_length));
            let values = self.alloc(Buffer::Cache(2 * c.value_length));
            let indices = self.alloc(Buffer::Cache(2 * c.indexer_key_length));
            let scores = self.tmp(self.plan.context);
            let selected = self.tmp(c.indexer_top_k);
            let dst = self.tmp(c.head_count * c.value_length);
            self.plan.ops.push(Op::Dsa { q, k, v, iq, ik, iw, keys, values, indices, scores, selected, dst });
            dst
        } else {
            let beta = self.mat("ssm_beta", x);
            let alpha = self.mat("ssm_alpha", x);
            let gate = self.mat("attn_gate", x);
            let kernel = self.weight("ssm_conv1d");
            let a = self.weight("ssm_a");
            let bias = self.weight("ssm_dt.bias");
            let norm = self.weight("ssm_norm");
            let history = self.alloc(Buffer::State(4 * 3 * c.conv_channels()));
            let memory = self.alloc(Buffer::State(4 * c.ssm_state_size * c.ssm_inner_size));
            let tmp = self.tmp(c.conv_channels());
            let dst = self.tmp(c.ssm_inner_size);
            self.plan.ops.push(Op::Gdp { q, k, v, beta, alpha, gate, kernel, a, bias, norm,
                history, memory, tmp, dst });
            dst
        };
        let y = self.mat("attn_output", mixed);
        self.write("hc_attn_mix", "hc_attn_write", y);
        if kind != NemoChonkBlockKind::GdpOnly {
            let x = self.read("hc_ffn_read", "ffn_norm");
            let (up, down, n) = if routed.is_some() {
                ("ffn_up_shexp", "ffn_down_shexp", f)
            } else {
                ("ffn_up", "ffn_down", c.feed_forward_length[i])
            };
            let h = self.mat(up, x);
            self.plan.ops.push(Op::Act { x: h, n });
            let y = self.mat(down, h);
            if let Some(rhs) = routed {
                self.plan.ops.push(Op::Add { x: y, y: rhs, n: c.embedding_length });
            }
            self.write("hc_ffn_mix", "hc_ffn_write", y);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NemoChonkBackendKind {
    CpuOracle,
    CudaSplash { graph: bool },
    Metal,
}

impl NemoChonkBackendKind {
    pub fn native() -> Result<Self> {
        match ExecBackendKind::resolve_env()? {
            ExecBackendKind::Cuda => Ok(Self::CudaSplash { graph: true }),
            ExecBackendKind::Metal => Ok(Self::Metal),
            _ => Err(LlamaError::unsupported("NemoChonk requires CUDA or Metal")),
        }
    }
}

pub(crate) type LayerRows = BTreeMap<u32, (Vec<u8>, Vec<u8>)>;

/// The indexer's keys follow the attention keys in each saved K buffer.
#[derive(Clone)]
pub struct NemoChonkState {
    position: usize,
    layers: Range<usize>,
    recurrent: LayerRows,
    attention: LayerRows,
    tokens: Vec<u32>,
}

impl NemoChonkState {
    pub fn position(&self) -> usize { self.position }

    pub fn state_bytes(&self) -> usize {
        self.recurrent.values().chain(self.attention.values())
            .map(|(a, b)| a.len() + b.len()).sum::<usize>() + 4 * self.tokens.len()
    }

    pub(crate) fn into_rows(self) -> (LayerRows, LayerRows) {
        (self.recurrent, self.attention)
    }
}

/// A backend owns its live per-slot storage. Only the stage input and output
/// cross the device boundary during a forward pass.
trait NemoChonkBackend {
    fn step(&mut self, slot: usize, pos: usize, token: u32, input: &[f32]) -> Result<Vec<f32>>;
    fn prefill(&mut self, slot: usize, pos: usize, tokens: &[i32]) -> Result<Vec<f32>> {
        let mut out = Vec::new();
        for (i, &token) in tokens.iter().enumerate() {
            out = self.step(slot, pos + i, token as u32, &[])?;
        }
        Ok(out)
    }
    fn save(&self, slot: usize, state: &mut NemoChonkState, include_kv: bool) -> Result<()>;
    fn restore(&mut self, slot: usize, pos: usize, recurrent: &LayerRows,
        attention: Option<&LayerRows>, tokens: &[u32]) -> Result<()>;
    fn name(&self) -> String;
}

// The standalone reference exposes append only. Its portable checkpoint is
// the token prefix; device checkpoints always carry the actual state rows.
struct CpuOracle {
    model: LlamaModel,
    slots: Vec<(NemoChonkCpuOracle, Vec<u32>)>,
}

impl NemoChonkBackend for CpuOracle {
    fn step(&mut self, slot: usize, _: usize, token: u32, _: &[f32]) -> Result<Vec<f32>> {
        let (oracle, tokens) = &mut self.slots[slot];
        let out = oracle.forward(token)?;
        tokens.push(token);
        Ok(out)
    }

    fn save(&self, slot: usize, state: &mut NemoChonkState, _: bool) -> Result<()> {
        state.tokens.clone_from(&self.slots[slot].1);
        Ok(())
    }

    fn restore(&mut self, slot: usize, pos: usize, _: &LayerRows,
        _: Option<&LayerRows>, tokens: &[u32]) -> Result<()> {
        if pos != tokens.len() {
            return Err(LlamaError::format("NemoChonk oracle checkpoint mismatch"));
        }
        let mut oracle = NemoChonkCpuOracle::new(&self.model)?;
        for &token in tokens { oracle.forward(token)?; }
        self.slots[slot] = (oracle, tokens.to_vec());
        Ok(())
    }

    fn name(&self) -> String { "CPU oracle".into() }
}

struct Scheduled<D> {
    device: D,
    plan: Arc<Schedule>,
    weights: Arc<LoadedGgufWeights>,
    first: usize,
}

impl<D: Device> NemoChonkBackend for Scheduled<D> {
    fn step(&mut self, slot: usize, pos: usize, token: u32, input: &[f32]) -> Result<Vec<f32>> {
        if self.first == 0 {
            let id = self.weights.require_tensor_id("token_embd.weight")?;
            let row = token as usize;
            let x = self.weights.ctx.tensor_rows_f32(id, row..row + 1).map_err(LlamaError::format)?;
            self.device.run(slot, pos, &x.repeat(NemoChonkConfig::STREAMS))
        } else {
            self.device.run(slot, pos, input)
        }
    }

    fn prefill(&mut self, slot: usize, pos: usize, tokens: &[i32]) -> Result<Vec<f32>> {
        let id = self.weights.require_tensor_id("token_embd.weight")?;
        let mut streams = Vec::with_capacity(tokens.len() * 3 * self.plan.c.embedding_length);
        for &token in tokens {
            let row = token as usize;
            let x = self.weights.ctx.tensor_rows_f32(id, row..row + 1).map_err(LlamaError::format)?;
            for _ in 0..NemoChonkConfig::STREAMS { streams.extend_from_slice(&x); }
        }
        self.device.prefill(slot, pos, &streams)
    }

    fn save(&self, slot: usize, state: &mut NemoChonkState, include_kv: bool) -> Result<()> {
        let read = |id| {
            let size = match self.plan.buffers[id] {
                Buffer::State(n) => n,
                Buffer::Cache(n) => n * state.position,
                _ => unreachable!(),
            };
            if size == 0 { return Ok(Vec::new()); }
            self.device.read(slot, id, size)
        };
        let mut layer = self.first as u32;
        for &op in &self.plan.ops {
            match op {
                Op::Gdp { history, memory, .. } => {
                    state.recurrent.insert(layer, (read(history)?, read(memory)?));
                }
                Op::Dsa { keys, values, indices, .. } => {
                    if include_kv {
                        let mut k = read(keys)?;
                        k.extend(read(indices)?);
                        state.attention.insert(layer, (k, read(values)?));
                    }
                }
                _ => continue,
            }
            layer += 1;
        }
        Ok(())
    }

    fn restore(&mut self, slot: usize, pos: usize, recurrent: &LayerRows,
        attention: Option<&LayerRows>, _: &[u32]) -> Result<()> {
        let mut writes: Vec<(Id, &[u8])> = Vec::new();
        let mut layer = self.first as u32;
        let mismatch = || LlamaError::format("NemoChonk checkpoint layout mismatch");
        for &op in &self.plan.ops {
            match op {
                Op::Gdp { history, memory, .. } => {
                    let (h, m) = if pos == 0 && recurrent.is_empty() {
                        (&[][..], &[][..])
                    } else {
                        let (h, m) = recurrent.get(&layer).ok_or_else(mismatch)?;
                        (h.as_slice(), m.as_slice())
                    };
                    writes.extend([(history, h), (memory, m)]);
                }
                Op::Dsa { keys, values, indices, .. } => {
                    if let Some(rows) = attention {
                        let (k, v) = rows.get(&layer).ok_or_else(mismatch)?;
                        let Buffer::Cache(stride) = self.plan.buffers[keys] else { unreachable!() };
                        let (k, ik) = k.split_at_checked(pos * stride).ok_or_else(mismatch)?;
                        writes.extend([(keys, k), (indices, ik), (values, v.as_slice())]);
                    }
                }
                _ => continue,
            }
            layer += 1;
        }
        let reset = pos == 0 && recurrent.is_empty();
        for &(id, bytes) in &writes {
            let len = match self.plan.buffers[id] {
                Buffer::State(n) => n,
                Buffer::Cache(n) => n * pos,
                _ => unreachable!(),
            };
            if !reset && bytes.len() != len { return Err(mismatch()); }
        }
        for (id, bytes) in writes {
            if reset {
                if let Buffer::State(n) = self.plan.buffers[id] {
                    self.device.write(slot, id, &vec![0; n])?;
                }
            } else if !bytes.is_empty() {
                self.device.write(slot, id, bytes)?;
            }
        }
        Ok(())
    }

    fn name(&self) -> String { self.device.name() }
}

/// First stages accept token ids, intermediate stages accept and return three
/// contiguous residual streams, and only the last stage projects the logits.
pub struct NemoChonkRuntime {
    layers: Range<usize>,
    plan: Arc<Schedule>,
    positions: Vec<usize>,
    backend: Box<dyn NemoChonkBackend>,
}

impl NemoChonkRuntime {
    pub fn new(model: &LlamaModel, backend: NemoChonkBackendKind, context: usize, slots: usize) -> Result<Self> {
        Self::load_stage(model, 0..model.require_nemochonk()?.block_count, backend, context, slots)
    }

    pub fn load_stage(model: &LlamaModel, layers: Range<usize>, kind: NemoChonkBackendKind,
        context: usize, slots: usize) -> Result<Self> {
        let mut schedule = Schedule::build(model, layers.clone(), context, slots)?;
        if kind == NemoChonkBackendKind::CpuOracle {
            for b in &mut schedule.buffers {
                if let Buffer::Cache(n) = b { *n *= 2; }
            }
        }
        let plan = Arc::new(schedule);
        plan.memory()?;
        let first = layers.start;
        let backend: Box<dyn NemoChonkBackend> = if kind == NemoChonkBackendKind::CpuOracle
            && layers == (0..plan.c.block_count)
        {
            let slots = (0..slots).map(|_| Ok((NemoChonkCpuOracle::new(model)?, Vec::new())))
                .collect::<Result<_>>()?;
            Box::new(CpuOracle { model: model.clone(), slots })
        } else {
            let layout = GgufWeightLayout::nemochonk_stage(model, layers.clone())?;
            let weights = Arc::new(match layout.map_and_load(&model.gguf, 0) {
                Some(w) => w,
                None => layout.allocate_and_load(&model.gguf)?,
            });
            match kind {
                NemoChonkBackendKind::CpuOracle => {
                    let device = CpuStage::new(plan.clone(), weights.clone())?;
                    Box::new(Scheduled { device, plan: plan.clone(), weights, first })
                }
                #[cfg(makepad_llama_cuda_kernels)]
                NemoChonkBackendKind::CudaSplash { graph } => {
                    let device = crate::cuda_exec::nemochonk::CudaSplash::new(plan.clone(), &weights, graph)?;
                    Box::new(Scheduled { device, plan: plan.clone(), weights, first })
                }
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                NemoChonkBackendKind::Metal => {
                    let device = crate::metal_nemochonk::Metal::new(plan.clone(), weights.clone())?;
                    Box::new(Scheduled { device, plan: plan.clone(), weights, first })
                }
                _ => return Err(LlamaError::unsupported("requested NemoChonk backend is unavailable in this build")),
            }
        };
        Ok(Self { layers, plan, positions: vec![0; slots], backend })
    }

    pub fn layers(&self) -> Range<usize> { self.layers.clone() }
    pub fn config(&self) -> &NemoChonkConfig { &self.plan.c }
    pub fn device_name(&self) -> String { self.backend.name() }

    pub fn position(&self, slot: usize) -> Result<usize> {
        self.positions.get(slot).copied().ok_or_else(|| LlamaError::format("invalid NemoChonk slot"))
    }

    pub fn forward_stage(&mut self, slot: usize, token: u32, input: &[f32]) -> Result<Vec<f32>> {
        let pos = self.position(slot)?;
        let c = self.config();
        if pos >= self.plan.context || if self.layers.start == 0 {
            !input.is_empty() || token as usize >= c.vocab_size
        } else {
            input.len() != c.embedding_length * NemoChonkConfig::STREAMS
        } {
            return Err(LlamaError::format("invalid NemoChonk stage input or context exhausted"));
        }
        let out = self.backend.step(slot, pos, token, input)?;
        self.positions[slot] += 1;
        Ok(out)
    }

    pub fn decode(&mut self, slot: usize, token: u32) -> Result<Vec<f32>> {
        self.forward_stage(slot, token, &[])
    }

    /// Append the entire causal prompt and return the final output row.
    pub fn prefill(&mut self, slot: usize, tokens: &[i32]) -> Result<Vec<f32>> {
        let pos = self.position(slot)?;
        if self.layers.start != 0 || tokens.is_empty() || tokens.len() > self.plan.context - pos
            || tokens.iter().any(|&t| t as usize >= self.config().vocab_size)
        {
            return Err(LlamaError::format("invalid NemoChonk prompt or context exhausted"));
        }
        if tokens.len() == 1 { return self.decode(slot, tokens[0] as u32); }
        let out = self.backend.prefill(slot, pos, tokens)?;
        self.positions[slot] += tokens.len();
        Ok(out)
    }

    pub fn reset(&mut self, slot: usize) -> Result<()> {
        self.position(slot)?;
        self.backend.restore(slot, 0, &LayerRows::new(), None, &[])?;
        self.positions[slot] = 0;
        Ok(())
    }

    pub fn save_state(&self, slot: usize) -> Result<NemoChonkState> {
        self.capture(slot, true)
    }

    pub(crate) fn capture(&self, slot: usize, include_kv: bool) -> Result<NemoChonkState> {
        let mut state = NemoChonkState {
            position: self.position(slot)?, layers: self.layers.clone(),
            recurrent: LayerRows::new(), attention: LayerRows::new(), tokens: Vec::new(),
        };
        self.backend.save(slot, &mut state, include_kv)?;
        Ok(state)
    }

    pub fn restore_state(&mut self, slot: usize, state: &NemoChonkState) -> Result<()> {
        if state.layers != self.layers { return Err(LlamaError::format("NemoChonk stage mismatch")); }
        self.restore_rows(slot, state.position, &state.recurrent, Some(&state.attention), &state.tokens)
    }

    pub(crate) fn restore_rows(&mut self, slot: usize, pos: usize, recurrent: &LayerRows,
        attention: Option<&LayerRows>, tokens: &[u32]) -> Result<()> {
        self.position(slot)?;
        if pos > self.plan.context { return Err(LlamaError::format("NemoChonk prefix too long")); }
        self.backend.restore(slot, pos, recurrent, attention, tokens)?;
        self.positions[slot] = pos;
        Ok(())
    }

    pub(crate) fn plan_memory(model: &LlamaModel, slots: usize) -> Result<crate::SessionMemoryPlan> {
        let c = model.require_nemochonk()?;
        Schedule::build(model, 0..c.block_count, c.context_length, slots)?.memory()
    }

    pub fn memory(&self) -> Result<crate::SessionMemory> {
        let m = self.plan.memory()?;
        let attention_kv = self.plan.slots * self.plan.context * m.attention_kv_per_token;
        Ok(crate::SessionMemory {
            weights: m.weights, attention_kv, state: m.state, activations: m.activations_base,
            total: m.weights + attention_kv + m.state + m.activations_base,
            attention_kv_per_token: m.attention_kv_per_token, model_max_context: m.model_max_context,
            ..Default::default()
        })
    }
}

// A pipeline cut needs entry and exit at a residual boundary, which the
// whole-model reference deliberately doesn't expose. Interpret the same ops
// in F32 for CPU-only stage and transport tests.
struct CpuStage {
    plan: Arc<Schedule>,
    weights: Arc<LoadedGgufWeights>,
    rows: Vec<Vec<Vec<f32>>>,
}

fn dot(x: &[f32], y: &[f32]) -> f32 {
    x.iter().zip(y).map(|(x, y)| x * y).sum()
}

fn rms(mut x: Vec<f32>, w: &[f32], eps: f32) -> Vec<f32> {
    let inv = (dot(&x, &x) / x.len() as f32 + eps).sqrt().recip();
    for (x, w) in x.iter_mut().zip(w) { *x = *x * inv * w; }
    x
}

fn top(scores: &[f32], count: usize) -> Vec<usize> {
    let mut ids: Vec<_> = (0..scores.len()).collect();
    let cmp = |&a: &usize, &b: &usize| {
        if scores[a] == scores[b] { a.cmp(&b) } else { scores[b].total_cmp(&scores[a]) }
    };
    if ids.len() > count {
        ids.select_nth_unstable_by(count, cmp);
        ids.truncate(count);
    }
    ids.sort_unstable_by(cmp);
    ids
}

fn floats(bytes: &[u8]) -> Vec<f32> {
    bytes.chunks_exact(4).map(|v| f32::from_ne_bytes(v.try_into().unwrap())).collect()
}

impl CpuStage {
    fn new(plan: Arc<Schedule>, weights: Arc<LoadedGgufWeights>) -> Result<Self> {
        let mut rows = vec![Vec::new(); plan.buffers.len()];
        for (id, buf) in plan.buffers.iter().enumerate() {
            match buf {
                Buffer::State(n) => rows[id] = vec![0.0; n / 4],
                Buffer::Weight(t) if t.dimensions.len() == 1 || t.name.ends_with("_mix.weight")
                    || t.name.ends_with("ssm_conv1d.weight") =>
                {
                    rows[id] = floats(&plan.weight(&weights, id)?);
                }
                _ => {}
            }
        }
        Ok(Self { rows: vec![rows; plan.slots], plan, weights })
    }
}

impl Device for CpuStage {
    fn name(&self) -> String { "CPU stage".into() }

    fn prefill(&mut self, slot: usize, pos: usize, streams: &[f32]) -> Result<Vec<f32>> {
        let mut out = Vec::new();
        for (i, row) in streams.chunks_exact(3 * self.plan.c.embedding_length).enumerate() {
            out = self.run(slot, pos + i, row)?;
        }
        Ok(out)
    }

    fn read(&self, slot: usize, id: Id, bytes: usize) -> Result<Vec<u8>> {
        Ok(self.rows[slot][id][..bytes / 4].iter().flat_map(|x| x.to_ne_bytes()).collect())
    }

    fn write(&mut self, slot: usize, id: Id, bytes: &[u8]) -> Result<()> {
        self.rows[slot][id] = floats(bytes);
        Ok(())
    }

    fn run(&mut self, slot: usize, pos: usize, streams: &[f32]) -> Result<Vec<f32>> {
        let c = &self.plan.c;
        let s = self.plan.streams;
        let r = &mut self.rows[slot];
        r[s] = streams.to_vec();
        let d = c.embedding_length;
        let sigmoid = |v: f32| (1.0 + (-v).exp()).recip();
        let mat = |id, x: &[f32], expert: usize| -> Result<Vec<f32>> {
            let t = self.plan.tensor(id);
            let n = t.dimensions[1] as usize;
            let w = self.weights.require_tensor_id(&t.name)?;
            let mut out = Vec::with_capacity(n);
            let tile = (262144 / x.len()).max(1);
            let end = (expert + 1) * n;
            for row in (expert * n..end).step_by(tile) {
                let w = self.weights.ctx.tensor_rows_f32(w, row..end.min(row + tile)).map_err(LlamaError::format)?;
                out.extend(w.chunks_exact(x.len()).map(|y| dot(y, x)));
            }
            Ok(out)
        };
        for &op in &self.plan.ops {
            match op {
                Op::Read { read, norm, dst } => {
                    let x = (0..d).map(|i| (0..3).map(|j| r[s][j*d+i] * r[read][j]).sum()).collect();
                    r[dst] = rms(x, &r[norm], c.rms_epsilon);
                }
                Op::Write { mix, write, y } => {
                    for i in 0..d {
                        let prev = [r[s][i], r[s][d+i], r[s][2*d+i]];
                        for j in 0..3 {
                            r[s][j*d+i] = dot(&prev, &r[mix][3*j..]) + r[write][j] * r[y][i];
                        }
                    }
                }
                Op::Mat { w, x, dst } => r[dst] = mat(w, &r[x], 0)?,
                Op::MatId { w, x, ids, dst, broadcast } => {
                    let width = self.plan.tensor(w).dimensions[0] as usize;
                    let mut y = Vec::new();
                    for (i, &id) in r[ids].iter().enumerate() {
                        let offset = if broadcast { 0 } else { i * width };
                        y.extend(mat(w, &r[x][offset..offset + width], id.to_bits() as usize)?);
                    }
                    r[dst] = y;
                }
                Op::Act { x, n } => {
                    for v in &mut r[x][..n] { *v = (16.0 * (*v / 16.0).tanh()).max(0.0).powi(2); }
                }
                Op::Add { x, y, n } => {
                    for i in 0..n { r[x][i] += r[y][i]; }
                }
                Op::Route { logits, bias, ids, weights } => {
                    let probs: Vec<_> = r[logits].iter().copied().map(sigmoid).collect();
                    let base = match c.router_bias_space {
                        crate::RouterBiasSpace::Score => &probs,
                        crate::RouterBiasSpace::Logit => &r[logits],
                    };
                    let scores: Vec<_> = base.iter().zip(&r[bias]).map(|(z, b)| z + b).collect();
                    let routes = top(&scores, c.expert_used_count);
                    let sum = if c.expert_weights_norm {
                        routes.iter().map(|&i| probs[i]).sum::<f32>().max(1e-20)
                    } else { 1.0 };
                    r[ids] = routes.iter().map(|&id| f32::from_bits(id as u32)).collect();
                    r[weights] = routes.iter().map(|&i| probs[i] / sum * c.expert_weights_scale).collect();
                }
                Op::ReduceRms { x, weights, norm, dst } => {
                    let mut out = vec![0.0; c.moe_latent_size];
                    for (row, w) in r[x].chunks_exact(c.moe_latent_size).zip(&r[weights]) {
                        for (z, v) in out.iter_mut().zip(row) { *z += v * w; }
                    }
                    r[dst] = rms(out, &r[norm], c.rms_epsilon);
                }
                Op::LayerNorm { x, norm, bias, dst, n } => {
                    let mean = r[x].iter().sum::<f32>() / n as f32;
                    let centered = r[x].iter().map(|v| v - mean).collect();
                    let mut y = rms(centered, &r[norm], c.layer_norm_epsilon);
                    for (v, b) in y.iter_mut().zip(&r[bias]) { *v += b; }
                    r[dst] = y;
                }
                Op::Gdp { q, k, v, beta, alpha, gate, kernel, a, bias, norm, history, memory, tmp, dst } => {
                    let n = c.conv_channels();
                    let mut mixed = Vec::with_capacity(n);
                    for (i, z) in r[q].iter().chain(&r[k]).chain(&r[v]).enumerate() {
                        let taps = [r[history][i], r[history][n+i], r[history][2*n+i], *z];
                        let z = dot(&taps, &r[kernel][4*i..]);
                        mixed.push(z * sigmoid(z));
                    }
                    r[history].copy_within(n.., 0);
                    let mut offset = 2 * n;
                    for src in [q, k, v] {
                        for i in 0..r[src].len() {
                            r[history][offset] = r[src][i];
                            offset += 1;
                        }
                    }
                    let h = c.ssm_group_count;
                    for row in mixed[..4*h*128].chunks_exact_mut(128) {
                        let inv = dot(row, row).sqrt().max(1e-6).recip();
                        for v in row { *v *= inv; }
                    }
                    r[tmp] = mixed;
                    let mut state = std::mem::take(&mut r[memory]);
                    let mut out = Vec::with_capacity(h * 64);
                    for (head, m) in state.chunks_exact_mut(128 * 64).enumerate() {
                        let dt = r[alpha][head] + r[bias][head];
                        let mut g = (dt.max(0.0) + (-dt.abs()).exp().ln_1p()) * r[a][head];
                        if let Some(min) = c.decay_min { g = g.clamp(min, 0.0); }
                        let decay = g.exp();
                        for x in m.iter_mut() { *x *= decay; }
                        for j in 0..3 {
                            let t = j*h + head;
                            let key = &r[tmp][(h+t)*128..(h+t+1)*128];
                            let b = sigmoid(r[beta][t]);
                            for (col, value) in m.chunks_exact_mut(128).zip(&r[tmp][4*h*128+t*64..]) {
                                let delta = b * (value - dot(col, key));
                                for (v, k) in col.iter_mut().zip(key) { *v += k * delta; }
                            }
                        }
                        let y = m.chunks_exact(128).zip(&r[gate][head*64..]).map(|(col, &g)| {
                            dot(col, &r[tmp][head*128..]) * 128f32.sqrt().recip() * (g * sigmoid(g))
                        }).collect();
                        out.extend(rms(y, &r[norm][head*64..], c.rms_epsilon));
                    }
                    r[memory] = state;
                    r[dst] = out;
                }
                Op::Dsa { q, k, v, iq, ik, iw, keys, values, indices, scores, selected, dst } => {
                    for (cache, row) in [(keys, k), (values, v), (indices, ik)] {
                        let x = std::mem::take(&mut r[row]);
                        r[cache].truncate(pos * x.len());
                        r[cache].extend(x);
                    }
                    let ids = if pos < c.indexer_top_k {
                        (0..=pos).collect()
                    } else {
                        let scale = (r[iq].len() as f32).sqrt().recip();
                        r[scores] = r[indices].chunks_exact(128).map(|key| {
                            r[iq].chunks_exact(128).zip(&r[iw])
                                .map(|(q, w)| (w * scale) * dot(q, key).max(0.0)).sum()
                        }).collect();
                        top(&r[scores], c.indexer_top_k)
                    };
                    r[selected] = ids.iter().map(|&i| f32::from_bits(i as u32)).collect();
                    let mut out = Vec::with_capacity(r[q].len());
                    for head in r[q].chunks_exact(256) {
                        let logits: Vec<_> = ids.iter().map(|i| dot(head, &r[keys][i*256..]) / 16.0).collect();
                        let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                        let probs: Vec<_> = logits.iter().map(|x| (x - max).exp()).collect();
                        let sum = probs.iter().sum::<f32>();
                        let mut y = [0.0; 256];
                        for (&id, p) in ids.iter().zip(probs) {
                            for (z, v) in y.iter_mut().zip(&r[values][id*256..]) { *z += (p / sum) * v; }
                        }
                        out.extend(y);
                    }
                    r[dst] = out;
                }
            }
        }
        Ok(r[self.plan.output].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MiniNemoChonk, RouterBiasSpace};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(std::path::PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
    }

    fn fixture(space: RouterBiasSpace) -> Result<(Fixture, LlamaModel)> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let file = Fixture(std::env::temp_dir().join(format!(
            "nemochonk-runtime-{}-{}.gguf", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        MiniNemoChonk::new(space, (space == RouterBiasSpace::Logit).then_some(-20.0))?.write(&file.0)?;
        let model = LlamaModel::load(&file.0)?;
        Ok((file, model))
    }

    fn compare(expected: &[f32], actual: &[f32]) -> Result<u32> {
        assert_eq!(expected.len(), actual.len());
        assert!(actual.iter().all(|v| v.is_finite()), "nonfinite logits: {actual:?}");
        let error = expected.iter().zip(actual).map(|(x, y)| (x - y).abs()).fold(0f32, f32::max);
        assert!(error < 2e-3, "max_abs {error}: expected {expected:?}, got {actual:?}");
        let token = crate::session::argmax_token_id(expected)?;
        assert_eq!(token, crate::session::argmax_token_id(actual)?);
        Ok(token as u32)
    }

    #[test]
    fn cpu_stage_cuts_and_rollback() -> Result<()> {
        let (_file, model) = fixture(RouterBiasSpace::Logit)?;
        let cpu = NemoChonkBackendKind::CpuOracle;
        let mut full = NemoChonkRuntime::new(&model, cpu, 16, 1)?;
        let mut stages = [0..1, 1..3, 3..4].into_iter()
            .map(|r| NemoChonkRuntime::load_stage(&model, r, cpu, 16, 1))
            .collect::<Result<Vec<_>>>()?;
        assert!(stages[1].decode(0, 0).is_err());
        assert!(full.prefill(0, &[1, -1]).is_err());
        assert_eq!(full.position(0)?, 0);
        for token in [3, 5, 2, 7, 3, 9] {
            let mut row = Vec::new();
            for stage in &mut stages {
                row = stage.forward_stage(0, token, &row)?;
            }
            compare(&full.decode(0, token)?, &row)?;
        }
        let state = full.save_state(0)?;
        let snap = stages[1].save_state(0)?;
        let first = full.decode(0, 2)?;
        full.restore_state(0, &state)?;
        assert_eq!(full.decode(0, 2)?, first);
        stages[1].reset(0)?;
        stages[1].restore_state(0, &snap)?;
        let mut row = Vec::new();
        for stage in &mut stages { row = stage.forward_stage(0, 2, &row)?; }
        compare(&first, &row)?;
        Ok(())
    }

    #[cfg(any(makepad_llama_cuda_kernels, target_os = "macos"))]
    fn parity(kind: NemoChonkBackendKind) -> Result<()> {
        for space in [RouterBiasSpace::Score, RouterBiasSpace::Logit] {
            let (_file, model) = fixture(space)?;
            let mut cpu = NemoChonkRuntime::new(&model, NemoChonkBackendKind::CpuOracle, 16, 1)?;
            let mut gpu = NemoChonkRuntime::new(&model, kind, 16, 2)?;
            let prompt = [3, 5, 2];
            let mut token = compare(&cpu.prefill(0, &prompt)?, &gpu.prefill(0, &prompt)?)?;
            let saved = gpu.save_state(0)?;
            assert_eq!(saved.position(), 3);
            assert!(saved.state_bytes() > 0);
            let mut greedy = Vec::new();
            for _ in 0..5 {
                let expected = cpu.decode(0, token)?;
                let actual = gpu.decode(0, token)?;
                greedy.push((token, actual.clone()));
                token = compare(&expected, &actual)?;
            }
            gpu.reset(0)?;
            gpu.prefill(0, &[0, 1, 2, 3, 4])?;
            gpu.restore_state(0, &saved)?;
            gpu.restore_state(1, &saved)?;
            for (token, expected) in greedy {
                for slot in [1, 0] {
                    let actual = gpu.decode(slot, token)?;
                    assert_eq!(actual, expected);
                }
            }
        }
        Ok(())
    }

    #[cfg(any(makepad_llama_cuda_kernels, target_os = "macos"))]
    #[test]
    fn session_generation_and_shared_prefix() -> Result<()> {
        use crate::{GgufArray, GgufKeyValue, GgufString, GgufValue, LlamaSession, LlamaSessionConfig};
        use crate::slots::{SlotStep, StepPlan};
        use makepad_ai_loader::formats::gguf_write::{self, TensorSpec};
        let (_file, model) = fixture(RouterBiasSpace::Score)?;
        // The reference fixture is a tensor-only GGUF. Add a tiny tokenizer
        // through the real file format to exercise the production load path.
        let path = Fixture(_file.0.with_extension("vocab.gguf"));
        let mut kv = model.gguf.kv.clone();
        let pieces = (0..32).map(|i| GgufString::new(format!("t{i}").into_bytes())).collect();
        kv.push(GgufKeyValue { key: "tokenizer.ggml.tokens".into(),
            value: GgufValue::Array(GgufArray::String(pieces)) });
        let specs: Vec<_> = model.gguf.tensors.iter().map(|t| TensorSpec {
            name: t.name.clone(), dimensions: t.dimensions.clone(), tensor_type: t.tensor_type,
        }).collect();
        let layout = gguf_write::create(&path.0, &kv, &specs)?;
        let mut file = std::fs::OpenOptions::new().write(true).open(&path.0)?;
        for (i, t) in specs.iter().enumerate() {
            gguf_write::write_range(&mut file, &layout, i, 0, &model.gguf.read_tensor_bytes(&t.name)?)?;
        }
        drop(file);
        let config = LlamaSessionConfig { max_context: Some(16), max_sequences: 2, ..Default::default() };
        let plan = LlamaSession::plan_memory(&path.0, config)?;
        let mut session = LlamaSession::load(&path.0, config)?;
        assert_eq!(session.memory()?.state, plan.state);
        assert_eq!(session.attention_cache_bytes()?, 32 * 1280);
        let mut cpu = NemoChonkRuntime::new(&model, NemoChonkBackendKind::CpuOracle, 16, 1)?;
        let prompt = [3, 5, 2, 7, 3];
        session.append_tokens(&prompt)?;
        let token = compare(&cpu.prefill(0, &prompt)?, session.last_logits().unwrap())?;
        let snapshot = session.save_state()?;
        let shared = session.capture_solo_shared_prefix("system", true)?;
        let generation = session.continue_greedy(3)?;
        assert_eq!(generation.token_ids.len(), 3);
        assert_eq!(generation.token_ids[0], token as i32);
        assert!(!generation.text.is_empty());
        session.reset()?;
        session.restore_state(&snapshot)?;
        assert_eq!(generation.token_ids, session.continue_greedy(3)?.token_ids);
        session.reset()?;
        let mut steps = Vec::new();
        for slot in 0..2 {
            let base = slot * 16;
            session.restore_shared_prefix_to_slot(&shared, slot, base, slot)?;
            steps.push(SlotStep { slot, write_row: base + 5, key_lower_bound: base,
                position: 5, rope_pos: 5, state_row: slot });
        }
        let plan = StepPlan { slots: steps, width: 2, draft_depth: 0, attention_key_count: 22 };
        let rows = session.step_slots(&plan, &[token as i32, 1])?;
        compare(&cpu.decode(0, token)?, &rows[0])?;
        assert_ne!(rows[0], rows[1]);
        Ok(())
    }

    #[cfg(makepad_llama_cuda_kernels)]
    #[test]
    fn cuda_eager_and_graph_parity() -> Result<()> {
        for graph in [false, true] { parity(NemoChonkBackendKind::CudaSplash { graph })?; }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn metal_parity() -> Result<()> { parity(NemoChonkBackendKind::Metal) }
}
