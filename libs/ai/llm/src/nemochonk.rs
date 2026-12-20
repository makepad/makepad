//! NemoChonk text trunk, GGUF contract and single-sequence F32 reference.
#![forbid(unsafe_code)]

use crate::{
    GgufArray, GgufKeyValue, GgufString, GgufTensorInfo, GgufValue, GgufWeightLayout, LlamaError,
    LlamaModel, LoadedGgufWeights, LogitsProbeSpec, ModelExecutionPlan, ModelLayerInventory,
    ModelLayerRole, ModelTailProbePlan, ModelTensorInventory, NemoChonkBlockKind, NemoChonkConfig,
    ProbeInputKind, Result, RouterBiasSpace, TensorType,
};
use makepad_ai_loader::formats::gguf_write::{self, TensorSpec};
use makepad_ai_loader::quant::{block_size, f32_to_f16_rn};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const STEPS: usize = NemoChonkConfig::STEPS;
const STREAMS: usize = NemoChonkConfig::STREAMS;

struct Shape {
    layer: Option<usize>,
    suffix: &'static str,
    dimensions: Vec<u64>,
}

impl Shape {
    fn name(&self) -> String {
        match self.layer {
            Some(i) => format!("blk.{i}.{}", self.suffix),
            None => self.suffix.to_owned(),
        }
    }

    fn is_small_matrix(&self) -> bool {
        matches!(self.suffix, "hc_attn_mix.weight" | "hc_ffn_mix.weight" | "indexer.proj.weight")
    }

    fn accepts(&self, ty: TensorType) -> bool {
        use TensorType::*;
        if self.dimensions.len() == 1 {
            return ty == F32;
        }
        if self.is_small_matrix() || self.suffix == "ssm_conv1d.weight" {
            return matches!(ty, F32 | F16 | BF16);
        }
        self.dimensions[0] % ty.block_size() as u64 == 0
            && matches!(ty, F32 | F16 | BF16 | Q8_0 | Q4_0 | Q4_1 | Q5_0 | Q5_1
            | MXFP4 | Q2K | Q3K | Q4K | Q5K | Q6K | IQ2Xxs | IQ2Xs | IQ2S
            | IQ3Xxs | IQ3S | IQ4Nl | IQ4Xs)
    }
}

// One contract for the reader and fixture. GGML dimension zero is contiguous.
fn shapes(c: &NemoChonkConfig) -> Result<Vec<Shape>> {
    c.validate()?;
    let mut shapes = Vec::new();
    let mut push = |layer, suffix, dims: &[usize]| shapes.push(Shape {
        layer, suffix, dimensions: dims.iter().map(|&d| d as u64).collect(),
    });
    let d = c.embedding_length;
    push(None, "token_embd.weight", &[d, c.vocab_size]);
    push(None, "hc_head_read.weight", &[STREAMS]);
    push(None, "output_norm.weight", &[d]);
    push(None, "output.weight", &[d, c.vocab_size]);
    for i in 0..c.block_count {
        let kind = c.block_kind(i)?;
        let mut add = |suffix, dims: &[usize]| push(Some(i), suffix, dims);
        add("attn_norm.weight", &[d]);
        add("hc_attn_read.weight", &[STREAMS]);
        add("hc_attn_mix.weight", &[STREAMS, STREAMS]);
        add("hc_attn_write.weight", &[STREAMS]);
        if kind == NemoChonkBlockKind::DsaMoe {
            let idx = c.indexer_key_length;
            add("attn_q.weight", &[d, c.head_count * c.key_length]);
            add("attn_k.weight", &[d, c.key_length]);
            add("attn_v.weight", &[d, c.value_length]);
            add("attn_output.weight", &[c.head_count * c.value_length, d]);
            add("indexer.attn_k.weight", &[d, idx]);
            add("indexer.k_norm.weight", &[idx]);
            add("indexer.k_norm.bias", &[idx]);
            add("indexer.q_norm.weight", &[d]);
            add("indexer.q_norm.bias", &[d]);
            add("indexer.attn_q_b.weight", &[d, idx * c.indexer_head_count]);
            add("indexer.proj.weight", &[d, c.indexer_head_count]);
        } else {
            let h = c.ssm_group_count;
            let q = h * c.ssm_state_size;
            add("attn_q.weight", &[d, q]);
            add("attn_k.weight", &[d, STEPS * q]);
            add("attn_v.weight", &[d, STEPS * c.ssm_inner_size]);
            add("attn_output.weight", &[c.ssm_inner_size, d]);
            add("attn_gate.weight", &[d, c.ssm_inner_size]);
            add("ssm_conv1d.weight", &[c.ssm_conv_kernel, c.conv_channels()]);
            add("ssm_beta.weight", &[d, STEPS * h]);
            add("ssm_alpha.weight", &[d, h]);
            add("ssm_a", &[h]);
            add("ssm_dt.bias", &[h]);
            add("ssm_norm.weight", &[c.ssm_inner_size]);
        }
        if kind == NemoChonkBlockKind::GdpOnly {
            continue;
        }
        add("ffn_norm.weight", &[d]);
        add("hc_ffn_read.weight", &[STREAMS]);
        add("hc_ffn_mix.weight", &[STREAMS, STREAMS]);
        add("hc_ffn_write.weight", &[STREAMS]);
        if kind.has_moe() {
            let f = c.expert_feed_forward_length[i];
            let lat = c.moe_latent_size;
            add("hc_moe_read.weight", &[STREAMS]);
            add("ffn_pre_exp_norm.weight", &[d]);
            add("ffn_gate_inp.weight", &[d, c.expert_count]);
            add("exp_probs_b.bias", &[c.expert_count]);
            add("ffn_latent_down.weight", &[d, lat]);
            add("ffn_up_exps.weight", &[lat, f, c.expert_count]);
            add("ffn_down_exps.weight", &[f, lat, c.expert_count]);
            add("ffn_routed_norm.weight", &[lat]);
            add("ffn_latent_up.weight", &[lat, d]);
            add("ffn_up_shexp.weight", &[d, f]);
            add("ffn_down_shexp.weight", &[f, d]);
        } else {
            add("ffn_up.weight", &[d, c.feed_forward_length[i]]);
            add("ffn_down.weight", &[c.feed_forward_length[i], d]);
        }
    }
    Ok(shapes)
}

#[derive(Clone, Debug)]
pub struct NemoChonkTensors {
    pub inventory: ModelTensorInventory,
}

impl NemoChonkTensors {
    pub fn from_model(model: &LlamaModel) -> Result<Self> {
        Self::resolve(model.require_nemochonk()?, |name| model.tensor(name))
    }

    fn resolve<'a>(
        c: &NemoChonkConfig,
        lookup: impl Fn(&str) -> Option<&'a GgufTensorInfo>,
    ) -> Result<Self> {
        let shapes = shapes(c)?;
        let mut inventory = ModelTensorInventory::default();
        for (i, &kv) in c.head_count_kv.iter().enumerate() {
            inventory.layers.push(ModelLayerInventory {
                index: i as u32,
                role: if kv == 0 { ModelLayerRole::Recurrent } else { ModelLayerRole::Attention },
                tensors: BTreeMap::new(),
            });
        }
        for shape in shapes {
            let name = shape.name();
            let tensor = lookup(&name).or_else(|| {
                name.strip_suffix(".exp_probs_b.bias")
                    .and_then(|p| lookup(&format!("{p}.exp_probs_b")))
            }).ok_or_else(|| LlamaError::format(format!("missing NemoChonk tensor '{name}'")))?;
            if tensor.dimensions != shape.dimensions || !shape.accepts(tensor.tensor_type) {
                return Err(LlamaError::format(format!(
                    "invalid {}: got {:?} {}, expected {:?} with compatible type",
                    tensor.name, tensor.dimensions, tensor.tensor_type.name(), shape.dimensions
                )));
            }
            let tensors = match shape.layer {
                None => &mut inventory.globals,
                Some(i) => &mut inventory.layers[i].tensors,
            };
            let key = shape.suffix.strip_suffix(".weight").unwrap_or(shape.suffix);
            tensors.insert(key.to_owned(), tensor.clone());
        }
        Ok(Self { inventory })
    }

    pub(crate) fn execution_plan(self, model: &LlamaModel) -> Result<ModelExecutionPlan> {
        let c = model.require_nemochonk()?;
        let embedding_length = c.embedding_length as u32;
        let output = &self.inventory.globals["output"];
        let norm = &self.inventory.globals["output_norm"];
        Ok(ModelExecutionPlan {
            architecture: model.architecture.clone(),
            embedding_length,
            vocab_size: Some(c.vocab_size as u32),
            full_weights: model.nemochonk_weight_layout()?,
            tail_probe: ModelTailProbePlan {
                spec: LogitsProbeSpec {
                    input: ProbeInputKind::Embeddings {
                        hidden_size: embedding_length, input_type: TensorType::F32,
                    },
                    output_norm_name: norm.name.clone(),
                    output_name: output.name.clone(),
                    rms_epsilon: c.rms_epsilon,
                    final_logit_softcap: None,
                },
                weights: GgufWeightLayout::from_tensors([norm.clone(), output.clone()])?,
                extra_activation_bytes: 8 << 20,
            },
            hybrid_cache: None,
            inventory: self.inventory,
        })
    }
}

fn dot(x: &[f32], y: &[f32]) -> f32 {
    debug_assert_eq!(x.len(), y.len());
    x.iter().zip(y).map(|(a, b)| a * b).sum()
}

fn rms_norm(x: &mut [f32], norm: &[f32], eps: f32) {
    let inv = (dot(x, x) / x.len() as f32 + eps).sqrt().recip();
    for (v, w) in x.iter_mut().zip(norm) {
        *v = *v * inv * w;
    }
}

fn sigmoid(x: f32) -> f32 {
    (1.0 + (-x).exp()).recip()
}

fn silu(x: f32) -> f32 {
    x * sigmoid(x)
}

fn activation(x: f32) -> f32 {
    let y = (16.0 * (x / 16.0).tanh()).max(0.0);
    y * y
}

fn log_decay(dt: f32, a: f32, minimum: Option<f32>) -> f32 {
    let g = (dt.max(0.0) + (-dt.abs()).exp().ln_1p()) * a;
    match minimum {
        Some(min) if min < 0.0 => g.clamp(min, 0.0),
        _ => g,
    }
}

// Order only the selected prefix. Equal scores (including signed zeros) prefer earlier rows.
fn top_k(scores: &[f32], k: usize) -> Vec<usize> {
    let mut ids: Vec<_> = (0..scores.len()).collect();
    let cmp = |&a: &usize, &b: &usize| {
        if scores[a] == scores[b] { a.cmp(&b) } else { scores[b].total_cmp(&scores[a]) }
    };
    if k < ids.len() {
        ids.select_nth_unstable_by(k, cmp);
        ids.truncate(k);
    }
    ids.sort_unstable_by(cmp);
    ids
}

fn route(c: &NemoChonkConfig, logits: &[f32], bias: &[f32]) -> Vec<(usize, f32)> {
    let probs: Vec<_> = logits.iter().copied().map(sigmoid).collect();
    let base = match c.router_bias_space {
        RouterBiasSpace::Score => &probs[..],
        RouterBiasSpace::Logit => logits,
    };
    let scores: Vec<_> = base.iter().zip(bias).map(|(x, b)| x + b).collect();
    let ids = top_k(&scores, c.expert_used_count);
    let sum = if c.expert_weights_norm {
        ids.iter().map(|&i| probs[i]).sum::<f32>().max(1e-20)
    } else {
        1.0
    };
    ids.into_iter().map(|i| (i, probs[i] / sum * c.expert_weights_scale)).collect()
}

// The converter has already baked all three sets of coefficients. Each GGML
// row of mix gives the input coefficients for a single output stream.
fn wide_write(streams: &mut [f32], mix: &[f32], write: &[f32], y: &[f32]) {
    let d = y.len();
    for i in 0..d {
        let prev = [streams[i], streams[d + i], streams[2 * d + i]];
        for (s, row) in mix.chunks_exact(STREAMS).enumerate() {
            streams[s * d + i] = dot(row, &prev) + write[s] * y[i];
        }
    }
}

struct Params<'a> {
    c: &'a NemoChonkConfig,
    weights: &'a LoadedGgufWeights,
    tensors: &'a BTreeMap<String, GgufTensorInfo>,
}

impl Params<'_> {
    fn rows(&self, key: &str, rows: std::ops::Range<usize>) -> Result<Vec<f32>> {
        let id = self.weights.require_tensor_id(&self.tensors[key].name)?;
        self.weights.ctx.tensor_rows_f32(id, rows).map_err(LlamaError::format)
    }

    fn vector(&self, key: &str) -> Result<Vec<f32>> {
        self.rows(key, 0..1)
    }

    fn project(&self, key: &str, x: &[f32]) -> Result<Vec<f32>> {
        self.project_slice(key, x, 0)
    }

    // Decode just one 2D slice of a stacked expert matrix. Tile large matrices
    // (especially output.weight) to avoid a whole F32 copy of the vocabulary.
    fn project_slice(&self, key: &str, x: &[f32], slice: usize) -> Result<Vec<f32>> {
        let dims = &self.tensors[key].dimensions;
        debug_assert_eq!(x.len(), dims[0] as usize);
        let n = dims[1] as usize;
        let mut y = Vec::with_capacity(n);
        const TILE_FLOATS: usize = (1 << 20) / std::mem::size_of::<f32>();
        let rows_per_tile = (TILE_FLOATS / x.len()).max(1);
        let start = slice * n;
        for row in (start..start + n).step_by(rows_per_tile) {
            let w = self.rows(key, row..(row + rows_per_tile).min(start + n))?;
            y.extend(w.chunks_exact(x.len()).map(|r| dot(r, x)));
        }
        Ok(y)
    }

    fn read(&self, streams: &[f32], read: &str, norm: &str) -> Result<Vec<f32>> {
        let d = self.c.embedding_length;
        let mut x = vec![0.0; d];
        for (stream, w) in streams.chunks_exact(d).zip(self.vector(read)?) {
            for (v, s) in x.iter_mut().zip(stream) {
                *v += w * s;
            }
        }
        rms_norm(&mut x, &self.vector(norm)?, self.c.rms_epsilon);
        Ok(x)
    }

    fn write(&self, streams: &mut [f32], mix: &str, write: &str, y: &[f32]) -> Result<()> {
        wide_write(streams, &self.rows(mix, 0..STREAMS)?, &self.vector(write)?, y);
        Ok(())
    }

    fn ffn(&self, x: &[f32], up: &str, down: &str, expert: usize) -> Result<Vec<f32>> {
        let mut hidden = self.project_slice(up, x, expert)?;
        for v in &mut hidden {
            *v = activation(*v);
        }
        self.project_slice(down, &hidden, expert)
    }

    fn routed(&self, streams: &[f32]) -> Result<Vec<f32>> {
        let x = self.read(streams, "hc_moe_read", "ffn_pre_exp_norm")?;
        let logits = self.project("ffn_gate_inp", &x)?;
        let routes = route(self.c, &logits, &self.vector("exp_probs_b.bias")?);
        let latent = self.project("ffn_latent_down", &x)?;
        let mut sum = vec![0.0; latent.len()];
        for (id, w) in routes {
            let out = self.ffn(&latent, "ffn_up_exps", "ffn_down_exps", id)?;
            for (v, y) in sum.iter_mut().zip(out) {
                *v += w * y;
            }
        }
        rms_norm(&mut sum, &self.vector("ffn_routed_norm")?, self.c.rms_epsilon);
        self.project("ffn_latent_up", &sum)
    }

    fn block(&self, streams: &mut [f32], kind: NemoChonkBlockKind, state: &mut Mixer) -> Result<()> {
        let x = self.read(streams, "hc_attn_read", "attn_norm")?;
        // Both the router and the latent down projection precede the attention write.
        let routed = if kind.has_moe() { Some(self.routed(streams)?) } else { None };
        let mixed = match state {
            Mixer::Gdp(gdp) => gdp.step(self, &x)?,
            Mixer::Dsa(cache) => cache.step(self, &x)?,
        };
        let attn = self.project("attn_output", &mixed)?;
        self.write(streams, "hc_attn_mix", "hc_attn_write", &attn)?;
        if kind == NemoChonkBlockKind::GdpOnly {
            return Ok(());
        }
        let x = self.read(streams, "hc_ffn_read", "ffn_norm")?;
        let ffn = if let Some(routed) = routed {
            let mut shared = self.ffn(&x, "ffn_up_shexp", "ffn_down_shexp", 0)?;
            for (s, r) in shared.iter_mut().zip(routed) {
                *s += r;
            }
            shared
        } else {
            self.ffn(&x, "ffn_up", "ffn_down", 0)?
        };
        self.write(streams, "hc_ffn_mix", "hc_ffn_write", &ffn)
    }
}

struct GdpState {
    history: Vec<f32>,
    // Each value column stores its contiguous vector of key coefficients.
    memory: Vec<f32>,
}

impl GdpState {
    fn new(c: &NemoChonkConfig) -> Self {
        Self {
            history: vec![0.0; (c.ssm_conv_kernel - 1) * c.conv_channels()],
            memory: vec![0.0; c.ssm_state_size * c.ssm_inner_size],
        }
    }

    fn convolve(&mut self, qkv: &[f32], kernel: &[f32]) -> Vec<f32> {
        let n = qkv.len();
        let mut mixed = Vec::with_capacity(n);
        for (i, taps) in kernel.chunks_exact(4).enumerate() {
            let input = [self.history[i], self.history[n + i], self.history[2 * n + i], qkv[i]];
            mixed.push(silu(dot(taps, &input)));
        }
        self.history.copy_within(n.., 0);
        self.history[2 * n..].copy_from_slice(qkv);
        mixed
    }

    fn step(&mut self, p: &Params<'_>, x: &[f32]) -> Result<Vec<f32>> {
        let c = p.c;
        let h = c.ssm_group_count;
        let d = c.ssm_state_size;
        let v = c.ssm_inner_size / h;
        let mut qkv = p.project("attn_q", x)?;
        qkv.extend(p.project("attn_k", x)?);
        qkv.extend(p.project("attn_v", x)?);
        let mut mixed = self.convolve(&qkv, &p.rows("ssm_conv1d", 0..qkv.len())?);
        let (qk, values) = mixed.split_at_mut((STEPS + 1) * h * d);
        for row in qk.chunks_exact_mut(d) {
            let inv = dot(row, row).sqrt().max(1e-6).recip();
            for z in row { *z *= inv; }
        }
        let (queries, keys) = qk.split_at(h * d);
        let beta = p.project("ssm_beta", x)?;
        let alpha = p.project("ssm_alpha", x)?;
        let bias = p.vector("ssm_dt.bias")?;
        let a = p.vector("ssm_a")?;
        let norm = p.vector("ssm_norm")?;
        let mut out = p.project("attn_gate", x)?;
        let scale = (d as f32).sqrt().recip();
        for (head, memory) in self.memory.chunks_exact_mut(d * v).enumerate() {
            // Decay once per token, before the first of three rank-one updates.
            let decay = log_decay(alpha[head] + bias[head], a[head], c.decay_min).exp();
            for z in memory.iter_mut() { *z *= decay; }
            for step in 0..STEPS {
                let row = step * h + head;
                let k = &keys[row * d..(row + 1) * d];
                let b = sigmoid(beta[row]);
                for (col, value) in memory.chunks_exact_mut(d).zip(&values[row * v..]) {
                    let delta = b * (value - dot(col, k));
                    for (z, key) in col.iter_mut().zip(k) {
                        *z += key * delta;
                    }
                }
            }
            let q = &queries[head * d..(head + 1) * d];
            let y = &mut out[head * v..(head + 1) * v];
            for (gate, col) in y.iter_mut().zip(memory.chunks_exact(d)) {
                *gate = dot(col, q) * scale * silu(*gate);
            }
            rms_norm(y, &norm[head * v..(head + 1) * v], c.rms_epsilon);
        }
        Ok(out)
    }
}

fn layer_norm(mut x: Vec<f32>, weight: &[f32], bias: &[f32], eps: f32) -> Vec<f32> {
    let mean = x.iter().sum::<f32>() / x.len() as f32;
    for z in &mut x { *z -= mean; }
    let inv = (dot(&x, &x) / x.len() as f32 + eps).sqrt().recip();
    for ((z, w), b) in x.iter_mut().zip(weight).zip(bias) {
        *z = *z * inv * w + b;
    }
    x
}

struct KvRow {
    key: Vec<f32>,
    value: Vec<f32>,
    index: Vec<f32>,
}

#[derive(Default)]
struct DsaCache {
    rows: Vec<KvRow>,
}

impl DsaCache {
    fn candidates(&self, p: &Params<'_>, x: &[f32]) -> Result<Vec<usize>> {
        let c = p.c;
        if self.rows.len() <= c.indexer_top_k {
            return Ok((0..self.rows.len()).collect());
        }
        let input = layer_norm(x.to_vec(), &p.vector("indexer.q_norm")?,
            &p.vector("indexer.q_norm.bias")?, c.layer_norm_epsilon);
        let q = p.project("indexer.attn_q_b", &input)?;
        let mut weights = p.project("indexer.proj", x)?;
        let scale = (q.len() as f32).sqrt().recip();
        for w in &mut weights { *w *= scale; }
        let scores: Vec<f32> = self.rows.iter().map(|row| {
            q.chunks_exact(c.indexer_key_length).zip(&weights)
                .map(|(head, w)| w * dot(head, &row.index).max(0.0)).sum()
        }).collect();
        Ok(top_k(&scores, c.indexer_top_k))
    }

    fn attend(&self, q: &[f32], selected: &[usize]) -> Vec<f32> {
        let d = self.rows[0].key.len();
        let v = self.rows[0].value.len();
        let scale = (d as f32).sqrt().recip();
        let mut out = vec![0.0; q.len() / d * v];
        for (head, dst) in q.chunks_exact(d).zip(out.chunks_exact_mut(v)) {
            let mut scores: Vec<f32> = selected.iter()
                .map(|&i| dot(head, &self.rows[i].key) * scale).collect();
            let max = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            for s in &mut scores { *s = (*s - max).exp(); }
            let sum = scores.iter().sum::<f32>();
            for (&i, s) in selected.iter().zip(scores) {
                let prob = s / sum;
                for (y, value) in dst.iter_mut().zip(&self.rows[i].value) {
                    *y += prob * value;
                }
            }
        }
        out
    }

    fn step(&mut self, p: &Params<'_>, x: &[f32]) -> Result<Vec<f32>> {
        let q = p.project("attn_q", x)?;
        // No position transform. Dense-prefix index keys participate in later sparse steps.
        self.rows.push(KvRow {
            key: p.project("attn_k", x)?,
            value: p.project("attn_v", x)?,
            index: layer_norm(p.project("indexer.attn_k", x)?, &p.vector("indexer.k_norm")?,
                &p.vector("indexer.k_norm.bias")?, p.c.layer_norm_epsilon),
        });
        let selected = self.candidates(p, x)?;
        Ok(self.attend(&q, &selected))
    }
}

enum Mixer {
    Gdp(GdpState),
    Dsa(DsaCache),
}

/// F32 reference for one causal sequence. Only the chosen expert slices are decoded.
pub struct NemoChonkCpuOracle {
    config: NemoChonkConfig,
    tensors: NemoChonkTensors,
    weights: LoadedGgufWeights,
    states: Vec<Mixer>,
    position: usize,
}

impl NemoChonkCpuOracle {
    pub fn new(model: &LlamaModel) -> Result<Self> {
        let tensors = model.nemochonk_tensors()?;
        let layout = model.nemochonk_weight_layout()?;
        let weights = match layout.map_and_load(&model.gguf, 0) {
            Some(w) => w,
            None => layout.allocate_and_load(&model.gguf)?,
        };
        Ok(Self::from_weights(model.require_nemochonk()?.clone(), tensors, weights))
    }

    fn from_weights(config: NemoChonkConfig, tensors: NemoChonkTensors, weights: LoadedGgufWeights) -> Self {
        let states = config.head_count_kv.iter().map(|&kv| {
            if kv == 0 { Mixer::Gdp(GdpState::new(&config)) } else { Mixer::Dsa(DsaCache::default()) }
        }).collect();
        Self { config, tensors, weights, states, position: 0 }
    }

    pub fn config(&self) -> &NemoChonkConfig { &self.config }

    pub fn position(&self) -> usize { self.position }

    /// Append one token and return the unnormalized logits predicting the next.
    pub fn forward(&mut self, token: u32) -> Result<Vec<f32>> {
        let c = &self.config;
        let token = token as usize;
        if token >= c.vocab_size || self.position >= c.context_length {
            return Err(LlamaError::format(format!(
                "invalid NemoChonk token {token} or position {}", self.position
            )));
        }
        let inventory = &self.tensors.inventory;
        let global = Params { c, weights: &self.weights, tensors: &inventory.globals };
        let mut streams = global.rows("token_embd", token..token + 1)?.repeat(STREAMS);
        for (i, state) in self.states.iter_mut().enumerate() {
            let p = Params { tensors: &inventory.layers[i].tensors, ..global };
            p.block(&mut streams, c.block_kind(i)?, state)?;
        }
        let hidden = global.read(&streams, "hc_head_read", "output_norm")?;
        let logits = global.project("output", &hidden)?;
        self.position += 1;
        Ok(logits)
    }
}

/// Deterministic in-memory GGUF fixture with one block of each kind. It keeps
/// the production head widths and reduces the number of heads and experts.
pub struct MiniNemoChonk {
    config: NemoChonkConfig,
    tensors: BTreeMap<String, (GgufTensorInfo, Vec<u8>)>,
}

impl MiniNemoChonk {
    pub fn new(router_bias_space: RouterBiasSpace, decay_min: Option<f32>) -> Result<Self> {
        let config = NemoChonkConfig {
            block_count: 4, context_length: 64, embedding_length: 32, vocab_size: 32,
            hyper_connection_count: STREAMS, rms_epsilon: 1e-5, layer_norm_epsilon: 1e-6,
            head_count: 2, head_count_kv: vec![0, 0, 1, 0], key_length: 256, value_length: 256,
            indexer_head_count: 2, indexer_key_length: 128, indexer_top_k: 4,
            ssm_group_count: 2, ssm_time_step_rank: 2, ssm_state_size: 128,
            ssm_inner_size: 128, ssm_conv_kernel: 4, decay_min,
            feed_forward_length: vec![64, 0, 0, 0],
            expert_feed_forward_length: vec![0, 0, 256, 256],
            expert_count: 3, expert_used_count: 2, expert_shared_count: 1,
            moe_latent_size: 32, expert_gating_func: 2, expert_weights_norm: true,
            expert_weights_scale: 3.16, router_bias_space,
        };
        let mut seed = 0x721a_b54d;
        let mut tensors = BTreeMap::new();
        for shape in shapes(&config)? {
            let name = shape.name();
            let tensor_type = match shape.suffix {
                "ffn_up_exps.weight" => TensorType::MXFP4,
                "ffn_down_exps.weight" => TensorType::Q2K,
                "ssm_conv1d.weight" | "ffn_gate_inp.weight" => TensorType::F32,
                _ if shape.is_small_matrix() => TensorType::BF16,
                _ if shape.dimensions.len() == 1 => TensorType::F32,
                _ => TensorType::Q8_0,
            };
            let elements = shape.dimensions.iter().product::<u64>();
            let size_bytes = elements / tensor_type.block_size() as u64
                * block_size(tensor_type.ggml_type()) as u64;
            let info = GgufTensorInfo {
                name: name.clone(), dimensions: shape.dimensions, tensor_type, offset: 0, size_bytes,
            };
            let bytes = mini_payload(&info, &mut seed);
            tensors.insert(name, (info, bytes));
        }
        Ok(Self { config, tensors })
    }

    pub fn config(&self) -> &NemoChonkConfig { &self.config }

    /// Build a reference directly from the packed bytes, without file I/O.
    pub fn oracle(&self) -> Result<NemoChonkCpuOracle> {
        let tensors = NemoChonkTensors::resolve(&self.config, |name| self.tensors.get(name).map(|t| &t.0))?;
        let mut weights = tensors.inventory.weight_layout()?.allocate_context()?;
        for (name, (_, bytes)) in &self.tensors {
            let id = weights.require_tensor_id(name)?;
            weights.ctx.write_tensor_data(id, bytes).map_err(LlamaError::format)?;
        }
        Ok(NemoChonkCpuOracle::from_weights(self.config.clone(), tensors, weights))
    }

    /// Materialize the same fixture for file-backed loader and pipeline tests.
    pub fn write(&self, path: &Path) -> Result<()> {
        let specs: Vec<_> = self.tensors.values().map(|(t, _)| TensorSpec {
            name: t.name.clone(), dimensions: t.dimensions.clone(), tensor_type: t.tensor_type,
        }).collect();
        let layout = gguf_write::create(path, &self.metadata(), &specs)?;
        let mut file = fs::OpenOptions::new().write(true).open(path)?;
        for (i, (_, bytes)) in self.tensors.values().enumerate() {
            gguf_write::write_range(&mut file, &layout, i, 0, bytes)?;
        }
        Ok(())
    }

    fn metadata(&self) -> Vec<GgufKeyValue> {
        use GgufValue::{Array, Bool, Float32, String, Uint32};
        let c = &self.config;
        let string = |s: &str| GgufString::new(s.as_bytes().to_vec());
        let mut kv = vec![GgufKeyValue {
            key: "general.architecture".into(), value: String(string("nemochonk")),
        }];
        let mut add = |key: &str, value| kv.push(GgufKeyValue { key: format!("nemochonk.{key}"), value });
        for (key, n) in [
            ("block_count", c.block_count), ("context_length", c.context_length),
            ("embedding_length", c.embedding_length), ("vocab_size", c.vocab_size),
            ("hyper_connection.count", c.hyper_connection_count), ("attention.head_count", c.head_count),
            ("attention.key_length", c.key_length), ("attention.value_length", c.value_length),
            ("attention.indexer.head_count", c.indexer_head_count),
            ("attention.indexer.key_length", c.indexer_key_length), ("attention.indexer.top_k", c.indexer_top_k),
            ("ssm.group_count", c.ssm_group_count), ("ssm.time_step_rank", c.ssm_time_step_rank),
            ("ssm.state_size", c.ssm_state_size), ("ssm.inner_size", c.ssm_inner_size),
            ("ssm.conv_kernel", c.ssm_conv_kernel), ("expert_count", c.expert_count),
            ("expert_used_count", c.expert_used_count), ("expert_shared_count", c.expert_shared_count),
            ("moe_latent_size", c.moe_latent_size),
        ] {
            add(key, Uint32(n as u32));
        }
        for (key, values) in [
            ("attention.head_count_kv", &c.head_count_kv),
            ("feed_forward_length", &c.feed_forward_length),
            ("expert_feed_forward_length", &c.expert_feed_forward_length),
        ] {
            add(key, Array(GgufArray::Int32(values.iter().map(|&n| n as i32).collect())));
        }
        add("attention.layer_norm_rms_epsilon", Float32(c.rms_epsilon));
        add("attention.layer_norm_epsilon", Float32(c.layer_norm_epsilon));
        if let Some(min) = c.decay_min {
            add("ssm.decay_min", Float32(min));
        }
        add("expert_gating_func", Uint32(c.expert_gating_func));
        add("expert_weights_norm", Bool(c.expert_weights_norm));
        add("expert_weights_scale", Float32(c.expert_weights_scale));
        add("router_bias_space", String(string(match c.router_bias_space {
            RouterBiasSpace::Score => "score",
            RouterBiasSpace::Logit => "logit",
        })));
        kv
    }
}

fn mini_payload(t: &GgufTensorInfo, seed: &mut u32) -> Vec<u8> {
    let mut next = || {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 5;
        *seed
    };
    let mut bytes = vec![0; t.size_bytes as usize];
    let name = t.name.as_str();
    let size = block_size(t.tensor_type.ggml_type());
    let gain = (t.dimensions[0] as f32).sqrt().recip();
    for (i, b) in bytes.chunks_exact_mut(size).enumerate() {
        let codes = match t.tensor_type {
            TensorType::MXFP4 => {
                b[0] = 122;
                &mut b[1..]
            }
            TensorType::Q2K => {
                b[..16].fill(0x32);
                b[80..82].copy_from_slice(&f32_to_f16_rn(0.015625).to_le_bytes());
                b[82..84].copy_from_slice(&f32_to_f16_rn(0.015625).to_le_bytes());
                &mut b[16..80]
            }
            TensorType::Q8_0 => {
                let scale = if name == "token_embd.weight" { 1.0 / 128.0 } else { gain / 96.0 };
                b[..2].copy_from_slice(&f32_to_f16_rn(scale).to_le_bytes());
                &mut b[2..]
            }
            TensorType::F32 | TensorType::BF16 => {
                let x = if name.ends_with("_mix.weight") {
                    [0.875, 0.125, 0.0, 0.0, 0.75, 0.25, 0.0625, 0.0, 0.9375][i]
                } else if name.ends_with("_read.weight") {
                    [0.25, 0.5, 0.25][i]
                } else if name.ends_with("_write.weight") {
                    [0.5, 0.75, 1.125][i]
                } else if name.ends_with("ssm_conv1d.weight") {
                    [0.125, -0.25, 0.375, 0.875][i % 4]
                } else if name.ends_with("ssm_a") {
                    -0.5 - i as f32
                } else if name.ends_with("exp_probs_b.bias") {
                    [0.25, -0.05, 0.0][i]
                } else if name.ends_with(".bias") {
                    0.02 * ((i % 5) as f32 - 2.0)
                } else if t.dimensions.len() == 1 {
                    0.95 + 0.01 * (i % 11) as f32
                } else {
                    next() as i32 as f32 / 2147483648.0 * gain
                };
                let le = x.to_le_bytes();
                b.copy_from_slice(&le[4 - size..]);
                continue;
            }
            _ => unreachable!(),
        };
        for word in codes.chunks_exact_mut(4) {
            word.copy_from_slice(&next().to_le_bytes());
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::weights::TensorPlacement;
    use crate::{ggml_pad, LlamaArchitecture, GGML_MEM_ALIGN};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempFile(PathBuf);

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn load(fixture: &MiniNemoChonk) -> Result<(TempFile, LlamaModel)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "mini-nemochonk-{}-{}.gguf", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fixture.write(&path)?;
        let file = TempFile(path);
        let model = LlamaModel::load(&file.0)?;
        Ok((file, model))
    }

    fn round_trip(space: RouterBiasSpace, decay: Option<f32>) -> Result<()> {
        use NemoChonkBlockKind::*;
        let fixture = MiniNemoChonk::new(space, decay)?;
        let (_file, model) = load(&fixture)?;
        assert_eq!(model.architecture, LlamaArchitecture::NemoChonk);
        assert_eq!(model.require_nemochonk()?, fixture.config());
        assert_eq!((model.context_length()?, model.embedding_length()?), (64, 32));
        let plan = model.execution_plan()?;
        assert_eq!(plan.inventory.unique_tensor_count(), 100);
        for (i, kind) in [GdpDense, GdpOnly, DsaMoe, GdpMoe].into_iter().enumerate() {
            assert_eq!(model.require_nemochonk()?.block_kind(i)?, kind);
            assert_eq!(plan.inventory.layers[i].tensors.len(), [21, 15, 30, 30][i]);
        }
        let mut mapped = NemoChonkCpuOracle::new(&model)?;
        let mut direct = fixture.oracle()?;
        assert!(mapped.forward(32).is_err());
        assert_eq!(mapped.position(), 0);
        for token in [3, 5, 2, 7, 3, 9] {
            let logits = mapped.forward(token)?;
            assert_eq!(logits, direct.forward(token)?);
            assert_eq!(logits.len(), 32);
            assert!(logits.iter().all(|v| v.is_finite()));
            assert!(logits.windows(2).any(|w| w[0] != w[1]));
        }
        assert_eq!(mapped.position(), 6);
        Ok(())
    }

    #[test]
    fn nano_forward_round_trip() -> Result<()> {
        round_trip(RouterBiasSpace::Score, None)
    }

    #[test]
    fn flash_forward_round_trip() -> Result<()> {
        round_trip(RouterBiasSpace::Logit, Some(-20.0))
    }

    #[test]
    fn stage_loads_only_local_bytes_from_a_mixed_shard() -> Result<()> {
        let fixture = MiniNemoChonk::new(RouterBiasSpace::Score, None)?;
        let (_file, model) = load(&fixture)?;
        assert!(GgufWeightLayout::nemochonk_stage(&model, 1..1).is_err());
        assert!(GgufWeightLayout::nemochonk_stage(&model, 3..5).is_err());
        let mut count = 0;
        for i in 0..4 {
            let layout = GgufWeightLayout::nemochonk_stage(&model, i..i + 1)?;
            let loaded = layout.map_and_load(&model.gguf, 0).expect("mixed shard");
            assert_eq!(loaded.ctx.ro_split(), 0);
            assert_eq!(loaded.host_mmap_total_bytes(), 0);
            let mut local_bytes = 0;
            for (name, (_, bytes)) in &fixture.tensors {
                let local = name.starts_with(&format!("blk.{i}."))
                    || (i == 0 && name == "token_embd.weight")
                    || (i == 3 && (name.starts_with("output") || name == "hc_head_read.weight"));
                let expected = if local { TensorPlacement::DeviceResident } else { TensorPlacement::Skip };
                assert_eq!(layout.placement(name), expected, "{name}");
                assert_eq!(loaded.tensor_placement(name), expected, "{name}");
                if local {
                    let id = loaded.require_tensor_id(name)?;
                    assert_eq!(loaded.ctx.tensor_data(id).unwrap(), bytes);
                    local_bytes += ggml_pad(bytes.len(), GGML_MEM_ALIGN);
                    count += 1;
                } else {
                    assert!(loaded.tensor_id(name).is_none());
                }
            }
            assert_eq!(layout.total_bytes, local_bytes);
            assert_eq!(ggml_pad(loaded.ctx.used_mem(), GGML_MEM_ALIGN), local_bytes);
        }
        assert_eq!(count, fixture.tensors.len());
        Ok(())
    }

    #[test]
    fn tensor_contract_checks_shapes_and_small_matrix_types() -> Result<()> {
        let fixture = MiniNemoChonk::new(RouterBiasSpace::Logit, Some(-20.0))?;
        let (_file, mut model) = load(&fixture)?;
        for name in ["blk.0.hc_attn_mix.weight", "blk.3.hc_ffn_mix.weight", "blk.2.indexer.proj.weight"] {
            let i = model.gguf.tensors.iter().position(|t| t.name == name).unwrap();
            assert_eq!(model.gguf.tensors[i].tensor_type, TensorType::BF16);
            for ty in [TensorType::BF16, TensorType::F16, TensorType::F32] {
                model.gguf.tensors[i].tensor_type = ty;
                model.nemochonk_tensors()?;
            }
            model.gguf.tensors[i].tensor_type = TensorType::I16;
            assert!(model.nemochonk_tensors().is_err());
            model.gguf.tensors[i].tensor_type = TensorType::BF16;
        }
        let up = model.gguf.tensors.iter().position(|t| t.name == "blk.2.ffn_up_exps.weight").unwrap();
        model.gguf.tensors[up].tensor_type = TensorType::Q2K;
        assert!(model.nemochonk_tensors().is_err()); // 32 columns cannot hold a Q2_K block.
        model.gguf.tensors[up].tensor_type = TensorType::MXFP4;
        for i in 0..model.gguf.tensors.len() {
            model.gguf.tensors[i].dimensions[0] += 1;
            let err = model.nemochonk_tensors().unwrap_err().to_string();
            assert!(err.contains(&model.gguf.tensors[i].name));
            model.gguf.tensors[i].dimensions[0] -= 1;
        }
        Ok(())
    }

    #[test]
    fn full_size_tensor_counts_and_widths_from_metadata_only() -> Result<()> {
        let mut c = MiniNemoChonk::new(RouterBiasSpace::Score, None)?.config;
        for (blocks, sparse, d, h, latent, f, channels, count) in [
            (40, &[3, 7, 12, 17, 22, 27, 32, 36][..], 3072, 24, 768, 4096, 16896, 1048),
            (52, &[3, 7, 11, 15, 19, 23, 27, 32, 36, 40, 44, 48][..], 5632, 40, 1536, 7168, 28160, 1348),
        ] {
            c.block_count = blocks;
            c.embedding_length = d;
            c.vocab_size = 262144;
            c.ssm_group_count = h;
            c.ssm_time_step_rank = h;
            c.ssm_inner_size = h * 64;
            c.head_count = if blocks == 40 { 16 } else { 32 };
            c.indexer_head_count = c.head_count / 4;
            c.indexer_top_k = 2048;
            c.moe_latent_size = latent;
            c.expert_count = 512;
            c.expert_used_count = 10;
            c.head_count_kv = vec![0; blocks];
            c.feed_forward_length = vec![0; blocks];
            c.expert_feed_forward_length = vec![f; blocks];
            for i in [0, 1, blocks - 2, blocks - 1] {
                c.feed_forward_length[i] = 4 * d;
                c.expert_feed_forward_length[i] = 0;
            }
            for &i in sparse {
                c.expert_feed_forward_length[i - 1] = 0;
                c.head_count_kv[i] = 1;
            }
            let contract = shapes(&c)?;
            assert_eq!(contract.len(), count);
            let dims = |name: &str| &contract.iter().find(|t| t.name() == name).unwrap().dimensions;
            assert_eq!(dims("blk.0.ssm_conv1d.weight"), &[4, channels]);
            assert_eq!(dims("blk.3.ffn_up_exps.weight"), &[latent as u64, f as u64, 512]);
            assert_eq!(dims("blk.3.attn_output.weight"), &[(c.head_count * 256) as u64, d as u64]);
        }
        Ok(())
    }

    #[test]
    fn rejects_inconsistent_layer_metadata() -> Result<()> {
        let mini = MiniNemoChonk::new(RouterBiasSpace::Score, None)?;
        let (_file, model) = load(&mini)?;
        for (field, invalid) in [
            ("hyper_connection.count", GgufValue::Uint32(2)),
            ("attention.indexer.top_k", GgufValue::Uint32(0)),
            ("router_bias_space", GgufValue::String(GgufString::new(b"prob".to_vec()))),
            ("expert_used_count", GgufValue::Uint32(4)),
            ("ssm.time_step_rank", GgufValue::Uint32(1)),
            ("attention.head_count_kv", GgufValue::Array(GgufArray::Int32(vec![1, 0, 1, 0]))),
            ("feed_forward_length", GgufValue::Array(GgufArray::Int32(vec![1, 0, 1, 0]))),
            ("expert_feed_forward_length", GgufValue::Array(GgufArray::Int32(vec![0]))),
        ] {
            let mut gguf = model.gguf.clone();
            let key = format!("nemochonk.{field}");
            gguf.kv.iter_mut().find(|kv| kv.key == key).unwrap().value = invalid;
            assert!(NemoChonkConfig::from_gguf(&gguf).is_err(), "{field}");
        }
        Ok(())
    }

    fn params(oracle: &NemoChonkCpuOracle, layer: usize) -> Params<'_> {
        Params {
            c: &oracle.config,
            weights: &oracle.weights,
            tensors: &oracle.tensors.inventory.layers[layer].tensors,
        }
    }

    #[test]
    fn dsa_dense_prefix_and_sparse_top_k() -> Result<()> {
        let oracle = MiniNemoChonk::new(RouterBiasSpace::Score, None)?.oracle()?;
        let p = params(&oracle, 2);
        let x: Vec<_> = (0..32).map(|i| (i as f32 - 16.0) / 8.0).collect();
        let k = p.project("attn_k", &x)?;
        let v = p.project("attn_v", &x)?;
        let mut cache = DsaCache::default();
        for n in 1..=6 {
            let out = cache.step(&p, &x)?;
            let row = &cache.rows[n - 1];
            assert_eq!(row.key, k);
            assert!(row.index.iter().any(|z| z.abs() > 0.1));
            // Identical keys must keep the earliest positions at the sparse boundary.
            assert_eq!(cache.candidates(&p, &x)?, (0..n.min(4)).collect::<Vec<_>>());
            for (actual, expected) in out.iter().zip(v.iter().cycle()) {
                assert!((actual - expected).abs() < 1e-6);
            }
        }

        // Make an index key parallel to just one query head, orthogonal to the other.
        // Scaling this direction gives a known ordering, including ties and ReLU.
        let q_in = layer_norm(x.clone(), &p.vector("indexer.q_norm")?,
            &p.vector("indexer.q_norm.bias")?, 1e-6);
        let q = p.project("indexer.attn_q_b", &q_in)?;
        let (a, b) = q.split_at(128);
        let coeff = dot(a, b) / dot(b, b);
        let direction: Vec<_> = a.iter().zip(b).map(|(a, b)| a - coeff * b).collect();
        let positive = p.project("indexer.proj", &x)?[0] > 0.0;
        for (i, factor) in [-2.0, -1.0, 3.0, 1.0, 2.0, 3.0].into_iter().enumerate() {
            cache.rows[i].index = direction.iter().map(|z| z * factor).collect();
            cache.rows[i].key.fill(0.0);
            cache.rows[i].value.fill(i as f32);
        }
        let ids = cache.candidates(&p, &x)?;
        let expected = if positive { [2, 5, 4, 3] } else { [0, 1, 3, 4] };
        assert_eq!(ids, expected);
        let average = expected.iter().sum::<usize>() as f32 / 4.0;
        assert_eq!(cache.attend(&k, &ids), vec![average; 256]);
        Ok(())
    }

    #[test]
    fn mqa_softmax_scales_queries_and_excludes_unselected_rows() {
        let row = |key, value| KvRow { key: vec![key; 4], value: vec![value], index: vec![] };
        let cache = DsaCache { rows: vec![row(0.0, 1.0), row(10.0, 100.0), row(0.5, 3.0)] };
        let out = cache.attend(&[1.0, 1.0, 1.0, 1.0, -1.0, -1.0, -1.0, -1.0], &[0, 2]);
        assert!((out[0] - (1.0 + 2.0 * sigmoid(1.0))).abs() < 1e-6);
        assert!((out[1] - (1.0 + 2.0 * sigmoid(-1.0))).abs() < 1e-6);
    }

    #[test]
    fn gdp_decays_once_then_applies_three_step_major_updates() -> Result<()> {
        let oracle = MiniNemoChonk::new(RouterBiasSpace::Score, None)?.oracle()?;
        let p = params(&oracle, 1);
        let mut state = GdpState::new(p.c);
        let h = p.c.ssm_group_count;
        let d = p.c.ssm_state_size;
        let v = p.c.ssm_inner_size / h;
        let n = p.c.conv_channels();
        // A zero projection gives beta = 1/2. Supply one-hot keys through the
        // previous convolution tap (3/8) and three distinct values for head 0.
        state.memory[0] = 2.0;
        state.memory[d * v] = 1.0;
        for j in 0..3 {
            state.history[2 * n + (1 + j) * h * d] = 8.0;
            state.history[2 * n + 4 * h * d + j * h * v] = 8.0 * (j + 1) as f32;
        }
        let x = vec![0.0; p.c.embedding_length];
        let out = state.step(&p, &x)?;
        assert!(out.iter().all(|&x| x == 0.0));
        let decay = |dt: f32, a: f32| ((1.0 + dt.exp()).ln() * a).exp();
        let mut expected = 2.0 * decay(-0.04, -0.5);
        for z in [3.0f32, 6.0, 9.0] {
            expected = 0.5 * (expected + z / (1.0 + (-z).exp()));
        }
        assert!((state.memory[0] - expected).abs() < 1e-6);
        assert!((state.memory[d * v] - decay(-0.02, -1.5)).abs() < 1e-6);
        assert_eq!(state.history[n + h * d], 8.0);
        assert!(state.history[2 * n..].iter().all(|&z| z == 0.0));
        Ok(())
    }

    #[test]
    fn gdp_only_stops_after_attention_write() -> Result<()> {
        let oracle = MiniNemoChonk::new(RouterBiasSpace::Score, None)?.oracle()?;
        let p = params(&oracle, 1);
        assert!(!p.tensors.keys().any(|name| name.contains("ffn")));
        let mut expected: Vec<_> = (0..96).map(|i| i as f32 / 32.0).collect();
        let mut actual = expected.clone();
        let x = p.read(&expected, "hc_attn_read", "attn_norm")?;
        let mixed = GdpState::new(p.c).step(&p, &x)?;
        let y = p.project("attn_output", &mixed)?;
        p.write(&mut expected, "hc_attn_mix", "hc_attn_write", &y)?;
        assert_ne!(expected, actual);
        let mut state = Mixer::Gdp(GdpState::new(p.c));
        p.block(&mut actual, p.c.block_kind(1)?, &mut state)?;
        assert_eq!(actual, expected);
        Ok(())
    }

    #[test]
    fn shortcut_uses_pre_attention_streams_and_shared_expert_uses_post() -> Result<()> {
        let oracle = MiniNemoChonk::new(RouterBiasSpace::Score, None)?.oracle()?;
        let p = params(&oracle, 2);
        let before: Vec<_> = (0..96).map(|i| (i as f32 - 48.0) / 32.0).collect();
        let routed = p.routed(&before)?;
        let mut after = before.clone();
        let x = p.read(&before, "hc_attn_read", "attn_norm")?;
        let mixed = DsaCache::default().step(&p, &x)?;
        let attn = p.project("attn_output", &mixed)?;
        p.write(&mut after, "hc_attn_mix", "hc_attn_write", &attn)?;
        assert_ne!(p.routed(&after)?, routed);
        let x_ffn = p.read(&after, "hc_ffn_read", "ffn_norm")?;
        let shared = p.ffn(&x_ffn, "ffn_up_shexp", "ffn_down_shexp", 0)?;
        let y: Vec<_> = shared.iter().zip(routed).map(|(s, r)| s + r).collect();
        p.write(&mut after, "hc_ffn_mix", "hc_ffn_write", &y)?;
        let mut actual = before;
        p.block(&mut actual, p.c.block_kind(2)?, &mut Mixer::Dsa(DsaCache::default()))?;
        assert_eq!(actual, after);
        Ok(())
    }

    #[test]
    fn correction_bias_changes_selection_but_never_expert_weights() -> Result<()> {
        let mut c = MiniNemoChonk::new(RouterBiasSpace::Score, None)?.config;
        let logits = [2.0, 1.0, 0.0];
        let bias = [0.0, 0.0, 0.3];
        for (space, second) in [(RouterBiasSpace::Score, 2), (RouterBiasSpace::Logit, 1)] {
            c.router_bias_space = space;
            c.expert_weights_norm = true;
            let selected = route(&c, &logits, &bias);
            assert_eq!((selected[0].0, selected[1].0), (0, second));
            let w = sigmoid(logits[second]);
            assert_eq!(selected[1].1, w / (sigmoid(2.0) + w) * 3.16);
            c.expert_weights_norm = false;
            assert_eq!(route(&c, &logits, &bias)[1].1, w * 3.16);
        }
        assert_eq!(top_k(&[-0.0, 0.0, 1.0, 1.0], 3), [2, 3, 0]);
        Ok(())
    }

    #[test]
    fn baked_mix_is_row_major_and_clamps_are_applied_at_the_right_stage() {
        let mut streams = [1.0, 2.0, 4.0];
        wide_write(&mut streams, &[0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0],
            &[0.0, 0.5, 1.5], &[2.0]);
        assert_eq!(streams, [2.0, 5.0, 4.0]);
        assert_eq!(log_decay(200.0, -2.0, None), -400.0);
        assert_eq!(log_decay(200.0, -2.0, Some(-20.0)), -20.0);
        assert_eq!(log_decay(0.0, -1.0, Some(-20.0)), -std::f32::consts::LN_2);
        assert_eq!(activation(-5.0), 0.0);
        assert_eq!(activation(0.0), 0.0);
        assert!((activation(16.0) - 148.48657).abs() < 1e-4);
        assert_eq!(activation(1e6), 256.0);
    }
}
