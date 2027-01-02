use crate::error::{LlamaError, Result};
use crate::gemma4::*;
use crate::model::{Gemma4Config, LlamaModel};
use crate::plan::{ModelExecutionPlan, ModelTailProbePlan};
use crate::runtime::{
    AttentionBlockSpec, AttentionDecodeSpec, AttentionKvCacheSpec, AttentionQueryLayout, AttentionRopeSpec,
    DenseGatedFfnSpec, DenseLayerFfnSpec, DenseMoeFfnSpec, ExpertGatingFunc, HybridDecodeSpec,
    HybridDensePerLayerInputSpec, HybridLayerFfnSpec, HybridLayerSpec, HybridPerLayerInputLayerSpec,
    HybridPerLayerInputProjectSpec, LogitsProbeSpec, MoeFfnSpec, ProbeInputKind, RmsNormSpec,
};
use crate::weights::{GgufWeightLayout, LoadedGgufWeights};
use crate::{GgufTensorInfo, TensorId, TensorType, UnaryOp, GGML_ROPE_TYPE_NEOX};
use makepad_ai_loader::quant::get_rows_ggml_bytes_cpu_into;

/// The per-layer embedding row of image and audio spans: the padding token's.
const SPAN_TOKEN: i32 = 0;

pub fn gemma4_execution_plan(model: &LlamaModel) -> Result<ModelExecutionPlan> {
    gemma4_execution_plan_with_tensors(model, &model.gemma4_tensors()?)
}

pub(crate) fn gemma4_execution_plan_with_tensors(
    model: &LlamaModel,
    tensors: &Gemma4Tensors,
) -> Result<ModelExecutionPlan> {
    let c = model.require_gemma4()?;
    let globals = &tensors.inventory.globals;
    let (output_norm, token_embd) = (&globals[GEMMA4_OUTPUT_NORM], &globals[GEMMA4_TOKEN_EMBD]);
    Ok(ModelExecutionPlan {
        architecture: model.architecture.clone(),
        embedding_length: c.embedding_length,
        vocab_size: Some(tensors.vocab_size),
        full_weights: tensors.weight_layout(model.ple_in_vram())?,
        tail_probe: ModelTailProbePlan {
            spec: LogitsProbeSpec {
                input: ProbeInputKind::Embeddings {
                    hidden_size: c.embedding_length,
                    input_type: TensorType::F32,
                },
                output_norm_name: output_norm.name.clone(),
                output_name: token_embd.name.clone(),
                rms_epsilon: c.rms_epsilon,
                final_logit_softcap: c.final_logit_softcap,
            },
            weights: GgufWeightLayout::from_tensors([output_norm.clone(), token_embd.clone()])?,
            extra_activation_bytes: 8 << 20,
        },
        // The layer classes have different key widths, so the session sizes
        // the cache from the decode spec instead of one template width.
        hybrid_cache: None,
        inventory: tensors.inventory.clone(),
    })
}

pub fn gemma4_hybrid_decode_spec(
    model: &LlamaModel,
    max_context: u32,
    max_sequences: u32,
    attention_k_type: TensorType,
    attention_v_type: TensorType,
) -> Result<HybridDecodeSpec> {
    let tensors = model.gemma4_tensors()?;
    gemma4_hybrid_decode_spec_with_tensors(
        model, &tensors, max_context, max_sequences, attention_k_type, attention_v_type,
    )
}

pub(crate) fn gemma4_hybrid_decode_spec_with_tensors(
    model: &LlamaModel,
    tensors: &Gemma4Tensors,
    max_context: u32,
    max_sequences: u32,
    k_type: TensorType,
    v_type: TensorType,
) -> Result<HybridDecodeSpec> {
    let c = model.require_gemma4()?;
    let input = ProbeInputKind::TokenIds {
        token_embedding_name: GEMMA4_TOKEN_EMBD.into(),
        token_embedding_scale: Some((c.embedding_length as f32).sqrt()),
    };
    let cache = AttentionKvCacheSpec { max_context, max_sequences, k_type, v_type };
    let layers = (0..c.block_count as usize)
        .map(|layer| layer_spec(c, tensors, layer, input.clone(), cache.clone()))
        .collect::<Result<Vec<_>>>()?;
    let per_layer_input = c.has_per_layer_embeddings().then(|| {
        HybridPerLayerInputProjectSpec::Dense(HybridDensePerLayerInputSpec {
            token_embedding_name: GEMMA4_PER_LAYER_TOKEN_EMBD.into(),
            token_embedding_in_vram: model.ple_in_vram(),
            embedding_input_token: SPAN_TOKEN,
            token_embedding_scale: Some((c.per_layer_embedding_length as f32).sqrt()),
            model_proj_name: GEMMA4_PER_LAYER_MODEL_PROJ.into(),
            model_proj_scale: Some((c.embedding_length as f32).sqrt().recip()),
            proj_norm: RmsNormSpec { weight_name: GEMMA4_PER_LAYER_PROJ_NORM.into(), epsilon: c.rms_epsilon },
            hidden_size: c.per_layer_embedding_length,
            layer_count: c.block_count,
            combine_scale: Some(std::f32::consts::FRAC_1_SQRT_2),
        })
    });
    Ok(HybridDecodeSpec {
        input,
        output_norm_name: GEMMA4_OUTPUT_NORM.into(),
        output_name: GEMMA4_TOKEN_EMBD.into(),
        rms_epsilon: c.rms_epsilon,
        final_logit_softcap: c.final_logit_softcap,
        per_layer_input,
        layers,
        hidden_carry: None,
        mtp_prologue: None,
        recurrent_checkpoints: false,
    })
}

fn layer_spec(
    c: &Gemma4Config,
    tensors: &Gemma4Tensors,
    layer: usize,
    input: ProbeInputKind,
    cache: AttentionKvCacheSpec,
) -> Result<HybridLayerSpec> {
    let name = |suffix: &str| format!("blk.{layer}.{suffix}");
    let norm = |suffix: &str| RmsNormSpec { weight_name: name(suffix), epsilon: c.rms_epsilon };
    let class = c.class(layer);
    let source = c.kv_source_layer(layer)?;
    let head_dim = class.head_dim;
    let block = AttentionBlockSpec {
        input: input.clone(),
        input_norm_name: name("attn_norm.weight"),
        q_proj_name: name("attn_q.weight"),
        q_proj_scale_name: None,
        // The mixture model reads pictures in both directions, but only in its
        // windowed layers.
        q_layout: if c.is_moe() && c.sliding[layer] {
            AttentionQueryLayout::PlainBidirectionalSpans
        } else {
            AttentionQueryLayout::Plain
        },
        k_proj_name: name("attn_k.weight"),
        k_proj_scale_name: None,
        v_proj_name: tensors.inventory.layers[layer]
            .tensors
            .contains_key("attn_v.weight")
            .then(|| name("attn_v.weight")),
        v_proj_scale_name: None,
        output_proj_name: name("attn_output.weight"),
        output_proj_scale_name: None,
        q_norm_name: Some(name("attn_q_norm.weight")),
        k_norm_name: Some(name("attn_k_norm.weight")),
        v_norm_epsilon: Some(c.rms_epsilon),
        q_head_dim: head_dim,
        q_head_count: c.head_count,
        k_head_dim: head_dim,
        kv_head_count: c.head_count_kv[layer],
        v_head_dim: head_dim,
        rms_epsilon: c.rms_epsilon,
        rope: Some(AttentionRopeSpec {
            n_dims: head_dim as i32,
            sections: [0; 4],
            mode: GGML_ROPE_TYPE_NEOX,
            n_ctx_orig: c.context_length as i32,
            freq_base: class.freq_base,
            freq_scale: 1.0,
            ext_factor: 0.0,
            attn_factor: 1.0,
            beta_fast: 32.0,
            beta_slow: 1.0,
        }),
        rope_factors_name: (!c.sliding[layer]).then(|| GEMMA4_ROPE_FREQS.into()),
        // The query and key norms carry the scale.
        attention_scale: 1.0,
        causal: true,
        causal_window: class.window,
        residual: false,
    };
    let dense = DenseLayerFfnSpec {
        input_norm: Some(norm("ffn_norm.weight")),
        ffn: DenseGatedFfnSpec {
            gate_proj_name: name("ffn_gate.weight"),
            up_proj_name: name("ffn_up.weight"),
            down_proj_name: name("ffn_down.weight"),
            gate_proj_scale_name: None,
            up_proj_scale_name: None,
            down_proj_scale_name: None,
            gate_activation: UnaryOp::Gelu,
        },
    };
    let ffn = if c.is_moe() {
        HybridLayerFfnSpec::DenseMoe(Box::new(DenseMoeFfnSpec {
            dense,
            dense_output_norm: norm("post_ffw_norm_1.weight"),
            router_norm: norm("ffn_gate_inp.scale"),
            router_scale: (c.embedding_length as f32).sqrt().recip(),
            moe: MoeFfnSpec {
                input,
                input_norm: Some(norm("pre_ffw_norm_2.weight")),
                router_proj_name: name("ffn_gate_inp.weight"),
                expert_count: c.expert_count,
                expert_used_count: c.expert_used_count,
                gating_func: ExpertGatingFunc::SoftMax,
                normalize_selected_weights: true,
                weight_scale: 1.0,
                merged_gate_up_proj_name: Some(name("ffn_gate_up_exps.weight")),
                gate_proj_name: None,
                gate_proj_scale_name: None,
                up_proj_name: String::new(),
                up_proj_scale_name: None,
                down_proj_name: name("ffn_down_exps.weight"),
                down_proj_scale_name: Some(name("ffn_down_exps.scale")),
                activation: UnaryOp::Gelu,
                shared_expert: None,
            },
            moe_output_norm: norm("post_ffw_norm_2.weight"),
        }))
    } else {
        HybridLayerFfnSpec::Dense(dense)
    };
    Ok(HybridLayerSpec::Attention {
        layer_index: layer as u32,
        decode: AttentionDecodeSpec {
            block,
            cache,
            cache_layer_index: source as u32,
            write_kv: source == layer,
        },
        post_attention_norm: Some(norm("post_attention_norm.weight")),
        ffn,
        post_ffn_norm: Some(norm("post_ffw_norm.weight")),
        per_layer_input: c.has_per_layer_embeddings().then(|| HybridPerLayerInputLayerSpec {
            input_gate_name: name("inp_gate.weight"),
            proj_name: name("proj.weight"),
            post_norm: norm("post_norm.weight"),
            activation: UnaryOp::Gelu,
        }),
        output_scale_name: Some(name("layer_output_scale.weight")),
    })
}

// ---- CPU reference ----

/// One weight matrix, read a row at a time in its stored format.
#[derive(Clone, Copy)]
struct Matrix {
    id: TensorId,
    ggml_type: u32,
    cols: usize,
    rows: usize,
}

struct ReferenceLayer {
    /// Layer whose keys and values this one reads.
    source: usize,
    head_dim: usize,
    kv_heads: usize,
    window: usize,
    /// Rotation per position of each half-head element.
    rope: Vec<f32>,
    attn_norm: Vec<f32>,
    q: Matrix,
    q_norm: Vec<f32>,
    kv: Option<ReferenceKv>,
    output: Matrix,
    post_attention_norm: Vec<f32>,
    ffn_norm: Vec<f32>,
    ffn: [Matrix; 3],
    moe: Option<ReferenceMoe>,
    post_ffn_norm: Vec<f32>,
    per_layer: Option<(Matrix, Matrix, Vec<f32>)>,
    output_scale: f32,
}

struct ReferenceKv {
    k: Matrix,
    k_norm: Vec<f32>,
    /// Without it the values are the unnormalized keys.
    v: Option<Matrix>,
    keys: Vec<f32>,
    values: Vec<f32>,
}

struct ReferenceMoe {
    router: Matrix,
    router_norm: Vec<f32>,
    gate_up: Matrix,
    down: Matrix,
    expert_scale: Vec<f32>,
    dense_output_norm: Vec<f32>,
    input_norm: Vec<f32>,
    output_norm: Vec<f32>,
}

struct ReferencePerLayer {
    table: Matrix,
    model_proj: Matrix,
    proj_norm: Vec<f32>,
    inputs: Vec<f32>,
}

/// Working memory of one step, sized once for the widest layer.
struct ReferenceScratch {
    row: Vec<f32>,
    normed: Vec<f32>,
    q: Vec<f32>,
    attn: Vec<f32>,
    scores: Vec<f32>,
    gate: Vec<f32>,
    up: Vec<f32>,
    out: Vec<f32>,
    routed: Vec<f32>,
    router: Vec<f32>,
    order: Vec<usize>,
}

/// A single-stream Gemma 4 decoder on the CPU that shares no code with the
/// GPU graphs. Slow by design: it reads every weight in its stored format.
/// A step allocates nothing.
pub struct Gemma4CpuReference {
    config: Gemma4Config,
    weights: LoadedGgufWeights,
    embd: Matrix,
    output_norm: Vec<f32>,
    per_layer: Option<ReferencePerLayer>,
    layers: Vec<ReferenceLayer>,
    max_context: usize,
    position: usize,
    hidden: Vec<f32>,
    logits: Vec<f32>,
    scratch: ReferenceScratch,
}

struct MatrixReader<'a> {
    weights: &'a LoadedGgufWeights,
    row: &'a mut [f32],
}

impl MatrixReader<'_> {
    fn read(&mut self, m: &Matrix, index: usize) -> Result<&[f32]> {
        let data = self.weights.ctx.tensor_data(m.id).map_err(LlamaError::format)?;
        let row = &mut self.row[..m.cols];
        get_rows_ggml_bytes_cpu_into(data, m.ggml_type, m.cols, m.rows, &[index as i32], row)
            .ok_or_else(|| LlamaError::format("a reference weight row cannot be read"))?;
        Ok(row)
    }

    /// `out[i] = row(first + i) · x`
    fn mul(&mut self, m: &Matrix, first: usize, x: &[f32], out: &mut [f32]) -> Result<()> {
        for (i, out) in out.iter_mut().enumerate() {
            *out = dot(self.read(m, first + i)?, x);
        }
        Ok(())
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

fn rms_norm(x: &mut [f32], weight: Option<&[f32]>, epsilon: f32) {
    let scale = (dot(x, x) / x.len() as f32 + epsilon).sqrt().recip();
    match weight {
        Some(weight) => x.iter_mut().zip(weight).for_each(|(x, w)| *x *= scale * w),
        None => x.iter_mut().for_each(|x| *x *= scale),
    }
}

fn gelu(x: f32) -> f32 {
    let inner = (2.0 / std::f32::consts::PI).sqrt() * (x + 0.044715 * x * x * x);
    0.5 * x * (1.0 + inner.tanh())
}

fn softmax(x: &mut [f32]) {
    let max = x.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut sum = 0.0;
    for x in x.iter_mut() {
        *x = (*x - max).exp();
        sum += *x;
    }
    x.iter_mut().for_each(|x| *x /= sum);
}

fn rotate(head: &mut [f32], rope: &[f32], position: usize) {
    let (a, b) = head.split_at_mut(rope.len());
    for ((a, b), freq) in a.iter_mut().zip(b).zip(rope) {
        let (sin, cos) = (position as f32 * freq).sin_cos();
        (*a, *b) = (*a * cos - *b * sin, *a * sin + *b * cos);
    }
}

fn add(x: &mut [f32], y: &[f32]) {
    x.iter_mut().zip(y).for_each(|(x, y)| *x += y);
}

impl Gemma4CpuReference {
    pub fn new(model: &LlamaModel, max_context: usize) -> Result<Self> {
        let c = model.require_gemma4()?.clone();
        let tensors = model.gemma4_tensors()?;
        let layout = tensors.weight_layout(true)?;
        let weights = match layout.map_and_load(&model.gguf, 0) {
            Some(weights) => weights,
            None => layout.allocate_and_load(&model.gguf)?,
        };
        let matrix = |t: &GgufTensorInfo| -> Result<Matrix> {
            Ok(Matrix {
                id: weights.require_tensor_id(&t.name)?,
                ggml_type: t.tensor_type.ggml_type(),
                cols: t.dimensions[0] as usize,
                rows: t.dimensions[1..].iter().product::<u64>() as usize,
            })
        };
        let vector = |t: &GgufTensorInfo| -> Result<Vec<f32>> {
            let m = matrix(t)?;
            let mut row = vec![0.0; m.cols];
            MatrixReader { weights: &weights, row: &mut row }.read(&m, 0)?;
            Ok(row)
        };
        let globals = &tensors.inventory.globals;
        let rope_factors = vector(&globals[GEMMA4_ROPE_FREQS])?;
        let mut layers = Vec::with_capacity(c.block_count as usize);
        for (i, inventory) in tensors.inventory.layers.iter().enumerate() {
            let t = &inventory.tensors;
            let class = c.class(i);
            let head_dim = class.head_dim as usize;
            let rope = (0..head_dim / 2)
                .map(|k| {
                    let freq = class.freq_base.powf(-2.0 * k as f32 / head_dim as f32);
                    if c.sliding[i] { freq } else { freq / rope_factors[k] }
                })
                .collect();
            let kv_heads = c.head_count_kv[i] as usize;
            let cache = max_context * kv_heads * head_dim;
            let source = c.kv_source_layer(i)?;
            layers.push(ReferenceLayer {
                source,
                head_dim,
                kv_heads,
                window: class.window.map_or(usize::MAX, |w| w as usize),
                rope,
                attn_norm: vector(&t["attn_norm.weight"])?,
                q: matrix(&t["attn_q.weight"])?,
                q_norm: vector(&t["attn_q_norm.weight"])?,
                kv: if source == i {
                    Some(ReferenceKv {
                        k: matrix(&t["attn_k.weight"])?,
                        k_norm: vector(&t["attn_k_norm.weight"])?,
                        v: t.get("attn_v.weight").map(matrix).transpose()?,
                        keys: vec![0.0; cache],
                        values: vec![0.0; cache],
                    })
                } else {
                    None
                },
                output: matrix(&t["attn_output.weight"])?,
                post_attention_norm: vector(&t["post_attention_norm.weight"])?,
                ffn_norm: vector(&t["ffn_norm.weight"])?,
                ffn: [
                    matrix(&t["ffn_gate.weight"])?,
                    matrix(&t["ffn_up.weight"])?,
                    matrix(&t["ffn_down.weight"])?,
                ],
                moe: if c.is_moe() {
                    Some(ReferenceMoe {
                        router: matrix(&t["ffn_gate_inp.weight"])?,
                        router_norm: vector(&t["ffn_gate_inp.scale"])?,
                        gate_up: matrix(&t["ffn_gate_up_exps.weight"])?,
                        down: matrix(&t["ffn_down_exps.weight"])?,
                        expert_scale: vector(&t["ffn_down_exps.scale"])?,
                        dense_output_norm: vector(&t["post_ffw_norm_1.weight"])?,
                        input_norm: vector(&t["pre_ffw_norm_2.weight"])?,
                        output_norm: vector(&t["post_ffw_norm_2.weight"])?,
                    })
                } else {
                    None
                },
                post_ffn_norm: vector(&t["post_ffw_norm.weight"])?,
                per_layer: if c.has_per_layer_embeddings() {
                    Some((matrix(&t["inp_gate.weight"])?, matrix(&t["proj.weight"])?, vector(&t["post_norm.weight"])?))
                } else {
                    None
                },
                output_scale: vector(&t["layer_output_scale.weight"])?[0],
            });
        }
        let per_layer = if c.has_per_layer_embeddings() {
            let table = matrix(&globals[GEMMA4_PER_LAYER_TOKEN_EMBD])?;
            Some(ReferencePerLayer {
                table,
                model_proj: matrix(&globals[GEMMA4_PER_LAYER_MODEL_PROJ])?,
                proj_norm: vector(&globals[GEMMA4_PER_LAYER_PROJ_NORM])?,
                inputs: vec![0.0; table.cols],
            })
        } else {
            None
        };
        let embd = matrix(&globals[GEMMA4_TOKEN_EMBD])?;
        let output_norm = vector(&globals[GEMMA4_OUTPUT_NORM])?;
        let widest = weights.tensor_ids.values().filter_map(|&id| weights.ctx.tensor(id)).map(|t| t.ne[0]).max();
        let width = c.embedding_length as usize;
        let ffn = c.feed_forward_length.max(c.expert_feed_forward_length).max(c.per_layer_embedding_length) as usize;
        let heads = c.head_count as usize * c.sliding_class.head_dim.max(c.global_class.head_dim) as usize;
        Ok(Self {
            scratch: ReferenceScratch {
                row: vec![0.0; widest.unwrap_or(0) as usize],
                normed: vec![0.0; width],
                q: vec![0.0; heads],
                attn: vec![0.0; heads.max(width)],
                scores: vec![0.0; max_context],
                gate: vec![0.0; ffn],
                up: vec![0.0; ffn],
                out: vec![0.0; width],
                routed: vec![0.0; width],
                router: vec![0.0; c.expert_count as usize],
                order: Vec::with_capacity(c.expert_count as usize),
            },
            hidden: vec![0.0; width],
            logits: vec![0.0; tensors.vocab_size as usize],
            position: 0,
            max_context,
            embd,
            output_norm,
            per_layer,
            layers,
            weights,
            config: c,
        })
    }

    pub fn position(&self) -> usize {
        self.position
    }

    /// Append one token and return the logits that predict the next one.
    pub fn forward(&mut self, token: i32) -> Result<&[f32]> {
        let index = usize::try_from(token).ok().filter(|&t| t < self.embd.rows).ok_or_else(|| {
            LlamaError::format(format!("token {token} is outside the vocabulary"))
        })?;
        let mut reader = MatrixReader { weights: &self.weights, row: &mut self.scratch.row };
        self.hidden.copy_from_slice(reader.read(&self.embd, index)?);
        let scale = (self.hidden.len() as f32).sqrt();
        self.hidden.iter_mut().for_each(|x| *x *= scale);
        self.step(index)
    }

    /// Append one image or audio embedding.
    pub fn forward_embedding(&mut self, embedding: &[f32]) -> Result<&[f32]> {
        if embedding.len() != self.hidden.len() {
            return Err(LlamaError::format("embedding width does not match the model"));
        }
        self.hidden.copy_from_slice(embedding);
        self.step(SPAN_TOKEN as usize)
    }

    fn step(&mut self, per_layer_token: usize) -> Result<&[f32]> {
        let Self { config: c, weights, layers, hidden, scratch: s, position, .. } = self;
        let pos = *position;
        if pos >= self.max_context {
            return Err(LlamaError::format("the reference context is full"));
        }
        let eps = c.rms_epsilon;
        let width = hidden.len();
        let mut reader = MatrixReader { weights, row: &mut s.row };
        if let Some(p) = &mut self.per_layer {
            reader.mul(&p.model_proj, 0, hidden, &mut p.inputs)?;
            let ple = p.proj_norm.len();
            let proj_scale = (width as f32).sqrt().recip();
            let token_scale = (ple as f32).sqrt();
            for x in p.inputs.chunks_exact_mut(ple) {
                x.iter_mut().for_each(|x| *x *= proj_scale);
                rms_norm(x, Some(&p.proj_norm), eps);
            }
            let row = reader.read(&p.table, per_layer_token)?;
            for (x, t) in p.inputs.iter_mut().zip(row) {
                *x = (*x + t * token_scale) * std::f32::consts::FRAC_1_SQRT_2;
            }
        }
        for i in 0..layers.len() {
            // A layer reads keys of an earlier layer or its own.
            let (earlier, rest) = layers.split_at_mut(i);
            let l = &mut rest[0];
            let kv_width = l.kv_heads * l.head_dim;
            s.normed.copy_from_slice(hidden);
            rms_norm(&mut s.normed, Some(&l.attn_norm), eps);
            let q = &mut s.q[..l.q.rows];
            reader.mul(&l.q, 0, &s.normed, q)?;
            for head in q.chunks_exact_mut(l.head_dim) {
                rms_norm(head, Some(&l.q_norm), eps);
                rotate(head, &l.rope, pos);
            }
            if let Some(kv) = &mut l.kv {
                let keys = &mut kv.keys[pos * kv_width..][..kv_width];
                let values = &mut kv.values[pos * kv_width..][..kv_width];
                reader.mul(&kv.k, 0, &s.normed, keys)?;
                match &kv.v {
                    Some(v) => reader.mul(v, 0, &s.normed, values)?,
                    None => values.copy_from_slice(keys),
                }
                for (key, value) in keys.chunks_exact_mut(l.head_dim).zip(values.chunks_exact_mut(l.head_dim)) {
                    rms_norm(key, Some(&kv.k_norm), eps);
                    rotate(key, &l.rope, pos);
                    rms_norm(value, None, eps);
                }
            }
            let source = if l.source == i { l.kv.as_ref() } else { earlier[l.source].kv.as_ref() };
            let source = source.ok_or_else(|| LlamaError::format("a shared key layer has no keys"))?;
            let first = (pos + 1).saturating_sub(l.window);
            let attn = &mut s.attn[..l.q.rows];
            attn.fill(0.0);
            let heads_per_kv = c.head_count as usize / l.kv_heads;
            for (h, (q, out)) in q.chunks_exact(l.head_dim).zip(attn.chunks_exact_mut(l.head_dim)).enumerate() {
                let at = |t: usize| (t * l.kv_heads + h / heads_per_kv) * l.head_dim;
                let scores = &mut s.scores[first..=pos];
                for (t, score) in (first..).zip(scores.iter_mut()) {
                    *score = dot(q, &source.keys[at(t)..][..l.head_dim]);
                }
                softmax(scores);
                for (t, score) in (first..).zip(scores.iter()) {
                    let value = &source.values[at(t)..][..l.head_dim];
                    out.iter_mut().zip(value).for_each(|(out, v)| *out += score * v);
                }
            }
            reader.mul(&l.output, 0, attn, &mut s.out)?;
            rms_norm(&mut s.out, Some(&l.post_attention_norm), eps);
            add(hidden, &s.out);

            let gated = |reader: &mut MatrixReader, gate_up: [(&Matrix, usize); 2], down: (&Matrix, usize),
                         x: &[f32], ffn: usize, gate: &mut [f32], up: &mut [f32], out: &mut [f32]| {
                reader.mul(gate_up[0].0, gate_up[0].1, x, &mut gate[..ffn])?;
                reader.mul(gate_up[1].0, gate_up[1].1, x, &mut up[..ffn])?;
                gate[..ffn].iter_mut().zip(&up[..ffn]).for_each(|(g, u)| *g = gelu(*g) * u);
                reader.mul(down.0, down.1, &gate[..ffn], out)
            };
            s.normed.copy_from_slice(hidden);
            rms_norm(&mut s.normed, Some(&l.ffn_norm), eps);
            let [gate, up, down] = &l.ffn;
            gated(&mut reader, [(gate, 0), (up, 0)], (down, 0), &s.normed, gate.rows, &mut s.gate, &mut s.up, &mut s.out)?;
            if let Some(moe) = &l.moe {
                rms_norm(&mut s.out, Some(&moe.dense_output_norm), eps);
                s.normed.copy_from_slice(hidden);
                rms_norm(&mut s.normed, Some(&moe.router_norm), eps);
                let router_scale = (width as f32).sqrt().recip();
                s.normed.iter_mut().for_each(|x| *x *= router_scale);
                reader.mul(&moe.router, 0, &s.normed, &mut s.router)?;
                softmax(&mut s.router);
                s.order.clear();
                s.order.extend(0..s.router.len());
                s.order.sort_unstable_by(|&a, &b| s.router[b].total_cmp(&s.router[a]).then(a.cmp(&b)));
                s.order.truncate(c.expert_used_count as usize);
                let total: f32 = s.order.iter().map(|&e| s.router[e]).sum();
                s.normed.copy_from_slice(hidden);
                rms_norm(&mut s.normed, Some(&moe.input_norm), eps);
                s.routed.fill(0.0);
                let ffn = moe.down.cols;
                // The expert output passes through `attn`, which is free here.
                let expert_out = &mut s.attn[..width];
                for &e in &s.order {
                    let gate_up = [(&moe.gate_up, 2 * e * ffn), (&moe.gate_up, (2 * e + 1) * ffn)];
                    gated(&mut reader, gate_up, (&moe.down, e * width), &s.normed, ffn, &mut s.gate, &mut s.up, expert_out)?;
                    let weight = s.router[e] / total * moe.expert_scale[e];
                    s.routed.iter_mut().zip(expert_out.iter()).for_each(|(r, x)| *r += weight * x);
                }
                rms_norm(&mut s.routed, Some(&moe.output_norm), eps);
                add(&mut s.out, &s.routed);
            }
            rms_norm(&mut s.out, Some(&l.post_ffn_norm), eps);
            add(hidden, &s.out);

            if let (Some((gate, proj, norm)), Some(p)) = (&l.per_layer, &self.per_layer) {
                let g = &mut s.gate[..gate.rows];
                reader.mul(gate, 0, hidden, g)?;
                let input = &p.inputs[i * g.len()..][..g.len()];
                g.iter_mut().zip(input).for_each(|(g, x)| *g = gelu(*g) * x);
                reader.mul(proj, 0, g, &mut s.out)?;
                rms_norm(&mut s.out, Some(norm), eps);
                add(hidden, &s.out);
            }
            hidden.iter_mut().for_each(|x| *x *= l.output_scale);
        }
        rms_norm(hidden, Some(&self.output_norm), eps);
        reader.mul(&self.embd, 0, hidden, &mut self.logits)?;
        if let Some(cap) = c.final_logit_softcap {
            self.logits.iter_mut().for_each(|x| *x = (*x / cap).tanh() * cap);
        }
        *position += 1;
        Ok(&self.logits)
    }
}
