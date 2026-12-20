//! DeepSeek V4.1 tensor names, shapes and a small split GGUF for pipeline tests.
#![forbid(unsafe_code)]

use crate::model::{Csa2Mode, DeepSeekV41Config};
use crate::{
    GgufArray, GgufFile, GgufKeyValue, GgufString, GgufTensorInfo, GgufValue, LlamaError, LlamaModel,
    Result, TensorType,
};
use makepad_ai_loader::formats::gguf_write::{self, TensorSpec};
use makepad_ai_loader::quant::{block_size, f32_to_f16_rn};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Resolve names once against the full GGUF headers, without reading any tensor data.
#[derive(Clone, Debug)]
pub struct DeepSeekV41Tensors {
    names: BTreeMap<String, String>,
}

impl DeepSeekV41Tensors {
    pub fn from_model(model: &LlamaModel) -> Result<Self> {
        let c = model.require_deepseek_v41()?;
        c.validate()?;
        let mut names = BTreeMap::new();
        for (name, dimensions) in tensor_shapes(c, Some(model)) {
            let Some(tensor) = resolve(&model.gguf, &name) else {
                return Err(LlamaError::format(format!("missing DeepSeek V4.1 tensor '{name}'")));
            };
            if tensor.dimensions != dimensions {
                return Err(LlamaError::format(format!(
                    "expected {} dimensions {dimensions:?}, got {:?}", tensor.name, tensor.dimensions
                )));
            }
            if (dimensions.len() == 1 || name.ends_with(".ffn_gate_inp.weight"))
                && tensor.tensor_type != TensorType::F32
            {
                return Err(LlamaError::format(format!("expected f32 for {}", tensor.name)));
            }
            names.insert(name, tensor.name.clone());
        }
        Ok(Self { names })
    }

    pub(crate) fn execution_plan(&self, model: &LlamaModel) -> Result<crate::ModelExecutionPlan> {
        use crate::runtime::{LogitsProbeSpec, ProbeInputKind};
        use crate::{ModelLayerInventory, ModelLayerRole, ModelTailProbePlan, ModelTensorInventory};

        let c = model.require_deepseek_v41()?;
        let mut inventory = ModelTensorInventory {
            globals: BTreeMap::new(),
            layers: (0..c.n_layers()).map(|i| ModelLayerInventory {
                index: i as u32, role: ModelLayerRole::Attention, tensors: BTreeMap::new(),
            }).collect(),
        };
        for (canonical, actual) in &self.names {
            let tensor = model.gguf.require_tensor(actual)?.clone();
            let name = canonical.strip_suffix(".weight").unwrap_or(canonical);
            if let Some((i, suffix)) = name.strip_prefix("blk.").and_then(|s| s.split_once('.')) {
                let layer = i.parse::<usize>().map_err(|_| LlamaError::format("invalid layer index"))?;
                inventory.layers[layer].tensors.insert(suffix.to_owned(), tensor);
            } else {
                inventory.globals.insert(name.to_owned(), tensor);
            }
        }
        let output = &inventory.globals["output"];
        let norm = &inventory.globals["output_norm"];
        let embedding_length = c.n_embd as u32;
        Ok(crate::ModelExecutionPlan {
            architecture: model.architecture.clone(), embedding_length,
            vocab_size: Some(c.n_vocab as u32),
            full_weights: model.deepseek_v41_weight_layout()?,
            tail_probe: ModelTailProbePlan {
                spec: LogitsProbeSpec {
                    input: ProbeInputKind::Embeddings { hidden_size: embedding_length, input_type: TensorType::F32 },
                    output_norm_name: norm.name.clone(), output_name: output.name.clone(),
                    rms_epsilon: c.rms_norm_eps, final_logit_softcap: None,
                },
                weights: crate::weights::GgufWeightLayout::from_tensors([norm.clone(), output.clone()])?,
                extra_activation_bytes: 8 << 20,
            },
            hybrid_cache: None,
            inventory,
        })
    }

    /// Look up a tensor whose presence depends on the checkpoint (e.g. merged experts).
    pub fn get(&self, canonical: &str) -> Option<&str> {
        self.names.get(canonical).map(String::as_str)
    }

    /// Use for mandatory entries already validated by `from_model`.
    pub fn name(&self, canonical: &str) -> &str {
        &self.names[canonical]
    }
}

pub(crate) fn resolve<'a>(gguf: &'a GgufFile, canonical: &str) -> Option<&'a GgufTensorInfo> {
    if let Some(tensor) = gguf.get_tensor(canonical) {
        return Some(tensor);
    }
    let Some((i, suffix)) = canonical.strip_prefix("blk.").and_then(|s| s.split_once('.')) else {
        return gguf.get_tensor(match canonical {
            "token_embd.weight" => "model.embed_tokens.weight",
            "output_norm.weight" => "model.norm.weight",
            "output.weight" => "lm_head.weight",
            "enc_output_norm.weight" => "model.enc_output_norm.weight",
            _ => return None,
        });
    };
    let find = |s: &str| {
        gguf.get_tensor(&format!("blk.{i}.{s}"))
            .or_else(|| gguf.get_tensor(&format!("model.layers.{i}.{s}")))
    };
    if let Some(tensor) = gguf.get_tensor(&format!("model.layers.{i}.{suffix}")) {
        return Some(tensor);
    }
    if let Some((stem, part)) = suffix.strip_prefix("hc_").and_then(|s| s.split_once('_')) {
        return find(&format!("{stem}_hc_{part}"))
            .or_else(|| find(&format!("mhc_{stem}_h_{part}")))
            .or_else(|| find(&format!("mhc_{stem}_{part}")))
            .or_else(|| find(&suffix.replace(".weight", "_weight")));
    }
    match suffix {
        "engram.embd.weight" => find("engram_table.weight")
            .or_else(|| gguf.get_tensor(&format!("engram.layer_{i}.weight"))),
        "attn_norm.weight" => find("input_layernorm.weight"),
        "ffn_norm.weight" => find("post_attention_layernorm.weight"),
        "attn_q_a.weight" => find("self_attn.q_a_proj.weight"),
        "attn_q_a_norm.weight" => find("self_attn.q_a_layernorm.weight"),
        "attn_q_b.weight" => find("self_attn.q_b_proj.weight"),
        "attn_kv.weight" => find("attn_kv_a_mqa.weight")
            .or_else(|| find("self_attn.kv_a_proj_with_mqa.weight")),
        "attn_kv_a_norm.weight" => find("self_attn.kv_a_layernorm.weight"),
        "attn_output_a.weight" => find("self_attn.o_a_proj.weight"),
        "attn_output_b.weight" => find("self_attn.o_b_proj.weight"),
        "attn_idx_q.weight" => find("self_attn.indexer.wq_b.weight"),
        "attn_idx_k.weight" => find("self_attn.indexer.wk.weight"),
        "attn_idx_w.weight" => find("self_attn.indexer.weights_proj.weight"),
        "ffn_gate_inp.weight" => find("mlp.gate.weight"),
        "exp_probs_b" => find("exp_probs_b.bias").or_else(|| find("e_score_bias"))
            .or_else(|| find("mlp.gate.e_score_correction_bias")),
        "ffn_gate_exps.weight" => find("mlp.experts.gate_proj.weight"),
        "ffn_up_exps.weight" => find("mlp.experts.up_proj.weight"),
        "ffn_gate_up_exps.weight" => find("mlp.experts.gate_up_proj.weight"),
        "ffn_down_exps.weight" => find("mlp.experts.down_proj.weight"),
        "ffn_gate_shexp.weight" => find("mlp.shared_experts.gate_proj.weight"),
        "ffn_up_shexp.weight" => find("mlp.shared_experts.up_proj.weight"),
        "ffn_down_shexp.weight" => find("mlp.shared_experts.down_proj.weight"),
        _ => None,
    }
}

// One shape contract for the validator and the synthetic writer. Without a checkpoint,
// generate the split gate/up form and omit optional norms.
fn tensor_shapes(c: &DeepSeekV41Config, model: Option<&LlamaModel>) -> Vec<(String, Vec<u64>)> {
    let present = |name: &str| model.and_then(|m| resolve(&m.gguf, name)).is_some();
    let d = c.n_embd as u64;
    let q = c.q_lora_rank as u64;
    let rank = c.o_lora_rank as u64;
    let groups = c.o_groups as u64;
    let heads = c.n_heads as u64;
    let head_dim = c.d_head as u64;
    let key_dim = head_dim + if c.d_rope_separate { c.d_rope as u64 } else { 0 };
    let idx = c.index_head_dim as u64;
    let idx_heads = c.index_n_heads as u64;
    let ff = c.n_ff as u64;
    let shared = ff * c.n_shared_experts as u64;
    let experts = c.n_experts as u64;
    let mut shapes = vec![
        ("token_embd.weight".to_owned(), vec![d, c.n_vocab as u64]),
        ("output_norm.weight".to_owned(), vec![d]),
        ("output.weight".to_owned(), vec![d, c.n_vocab as u64]),
    ];
    if present("enc_output_norm.weight") {
        shapes.push(("enc_output_norm.weight".to_owned(), vec![d]));
    }
    for (i, &mode) in c.csa2_modes.iter().enumerate() {
        let mut add = |suffix: &str, dims: &[u64]| {
            shapes.push((format!("blk.{i}.{suffix}"), dims.to_vec()));
        };
        for stem in ["attn", "ffn"] {
            add(&format!("{stem}_norm.weight"), &[d]);
            add(&format!("hc_{stem}_pre.weight"), &[4]);
            add(&format!("hc_{stem}_post.weight"), &[4]);
            add(&format!("hc_{stem}_res.weight"), &[16]);
        }
        add("attn_q_a.weight", &[d, q]);
        add("attn_q_a_norm.weight", &[q]);
        add("attn_q_b.weight", &[q, heads * key_dim]);
        add("attn_output_a.weight", &[heads * head_dim / groups, rank, groups]);
        add("attn_output_b.weight", &[rank * groups, d]);
        if mode == Csa2Mode::Full {
            add("attn_kv.weight", &[d, key_dim]);
            if present(&format!("blk.{i}.attn_kv_a_norm.weight")) {
                add("attn_kv_a_norm.weight", &[head_dim]);
            }
            add("attn_idx_k.weight", &[d, idx]);
        }
        if mode != Csa2Mode::Reuse {
            add("attn_idx_q.weight", &[q, idx * idx_heads]);
            add("attn_idx_w.weight", &[d, idx_heads]);
        }
        add("ffn_gate_inp.weight", &[d, experts]);
        add("exp_probs_b", &[experts]);
        if present(&format!("blk.{i}.ffn_gate_up_exps.weight")) {
            add("ffn_gate_up_exps.weight", &[d, 2 * ff, experts]);
        } else {
            add("ffn_gate_exps.weight", &[d, ff, experts]);
            add("ffn_up_exps.weight", &[d, ff, experts]);
        }
        add("ffn_down_exps.weight", &[ff, d, experts]);
        add("ffn_gate_shexp.weight", &[d, shared]);
        add("ffn_up_shexp.weight", &[d, shared]);
        add("ffn_down_shexp.weight", &[shared, d]);
        if c.engram_layers.contains(&i) {
            let rows = c.engram_primes.iter().map(|&n| u64::from(n)).sum();
            let width = c.engram_dim as u64;
            let projection = width * c.engram_primes.len() as u64;
            add("engram.embd.weight", &[width, rows]);
            add("engram.k_proj.weight", &[projection, d]);
            add("engram.v_proj.weight", &[projection, d]);
            add("engram.q_norm.weight", &[d]);
            add("engram.k_norm.weight", &[d]);
            add("engram.post.weight", &[4]);
        }
    }
    shapes
}

/// Deterministic encoder and decoder GGUF shards for CPU, GPU and pipeline tests.
/// Keep the fixture alive until all stages have opened their mappings.
#[derive(Debug)]
pub struct MiniDeepSeekV41 {
    paths: [PathBuf; 2],
}

impl MiniDeepSeekV41 {
    pub fn path(&self) -> &Path {
        &self.paths[0]
    }

    pub fn new() -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("deepseek-v41-{}-{id}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        };
        let fixture = Self {
            paths: [1, 2].map(|n| dir.join(format!("mini-{n:05}-of-00002.gguf"))),
        };
        let c = DeepSeekV41Config::mini();
        let mut shards = [Vec::new(), Vec::new()];
        let shapes = tensor_shapes(&c, None);
        let total = shapes.len();
        for (name, dimensions) in shapes {
            let layer = name.strip_prefix("blk.").and_then(|s| s.split_once('.'))
                .and_then(|(i, _)| i.parse::<usize>().ok());
            let decoder = layer.map_or(name.starts_with("output"), |i| i >= c.num_encoder_layers);
            let tensor_type = if name.ends_with("ffn_down_exps.weight") {
                TensorType::IQ2Xs
            } else if name.ends_with("ffn_gate_exps.weight") || name.ends_with("ffn_up_exps.weight") {
                if layer.unwrap() % 2 == 0 { TensorType::IQ3Xxs } else { TensorType::IQ2S }
            } else if dimensions.len() == 1 || name.ends_with("ffn_gate_inp.weight")
                || name.ends_with("attn_q_b.weight") || name.ends_with("attn_idx_q.weight")
                || name.ends_with("attn_output_b.weight")
            {
                TensorType::F32
            } else {
                TensorType::Q8_0
            };
            shards[usize::from(decoder)].push(TensorSpec { name, dimensions, tensor_type });
        }

        let mut seed = 0x7f4a_7c15_d1ce_b00c;
        for (n, specs) in shards.iter().enumerate() {
            let mut kv = vec![
                GgufKeyValue { key: "split.no".into(), value: GgufValue::Uint16(n as u16) },
                GgufKeyValue { key: "split.count".into(), value: GgufValue::Uint16(2) },
                GgufKeyValue { key: "split.tensors.count".into(), value: GgufValue::Uint64(total as u64) },
            ];
            if n == 0 {
                mini_metadata(&c, &mut kv);
            }
            let path = &fixture.paths[n];
            let layout = gguf_write::create(path, &kv, specs)?;
            let mut file = fs::OpenOptions::new().write(true).open(path)?;
            for (index, tensor) in layout.tensors.iter().enumerate() {
                let bytes = mini_payload(tensor, &mut seed);
                gguf_write::write_range(&mut file, &layout, index, 0, &bytes)?;
            }
        }
        Ok(fixture)
    }
}

impl Drop for MiniDeepSeekV41 {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = fs::remove_file(path);
        }
        if let Some(dir) = self.path().parent() {
            let _ = fs::remove_dir(dir);
        }
    }
}

fn mini_metadata(c: &DeepSeekV41Config, kv: &mut Vec<GgufKeyValue>) {
    let mut add = |key: &str, value| kv.push(GgufKeyValue { key: key.to_owned(), value });
    add("general.architecture", GgufValue::String(GgufString::new(b"deepseek4".to_vec())));
    let tokens = (0..c.n_vocab).map(|i| GgufString::new(i.to_string().into_bytes())).collect();
    add("tokenizer.ggml.tokens", GgufValue::Array(GgufArray::String(tokens)));
    for (field, n) in [
        ("context_length", c.context_length), ("n_embd", c.n_embd), ("n_vocab", c.n_vocab),
        ("num_encoder_layers", c.num_encoder_layers), ("num_decoder_layers", c.num_decoder_layers),
        ("q_lora_rank", c.q_lora_rank), ("o_lora_rank", c.o_lora_rank), ("o_groups", c.o_groups),
        ("n_experts", c.n_experts), ("top_k", c.top_k), ("n_ff", c.n_ff),
        ("n_win", c.n_win), ("engram_dim", c.engram_dim),
    ] {
        add(&format!("deepseek4.{field}"), GgufValue::Uint32(n as u32));
    }
    for (field, x) in [
        ("rms_norm_eps", c.rms_norm_eps), ("swiglu_limit", c.swiglu_limit),
        ("routed_scaling_factor", c.routed_scaling_factor),
    ] {
        add(&format!("deepseek4.{field}"), GgufValue::Float32(x));
    }
    let modes = c.csa2_modes.iter().map(|&mode| mode as u32).collect();
    let layers = c.engram_layers.iter().map(|&i| i as u32).collect();
    add("deepseek4.csa2_modes", GgufValue::Array(GgufArray::Uint32(modes)));
    add("deepseek4.engram_layers", GgufValue::Array(GgufArray::Uint32(layers)));
    add("deepseek4.engram_pad_id", GgufValue::Uint32(c.engram_pad_id));
    add("deepseek4.engram_primes", GgufValue::Array(GgufArray::Uint32(c.engram_primes.to_vec())));
    add("deepseek4.engram_multipliers", GgufValue::Array(GgufArray::Uint64(c.engram_multipliers.to_vec())));
}

fn mini_payload(t: &GgufTensorInfo, seed: &mut u64) -> Vec<u8> {
    let mut next = || {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    };
    let mut out = vec![0u8; t.size_bytes as usize];
    let name = t.name.as_str();
    let width = t.dimensions[0] as usize;
    let gain = 0.4 / (width as f32).sqrt();
    if t.tensor_type == TensorType::F32 {
        for (i, dst) in out.chunks_exact_mut(4).enumerate() {
            let x: f32 = if t.dimensions.len() > 1 {
                let magnitude = if name.ends_with("ffn_gate_inp.weight") { 0.005 } else { gain * 3f32.sqrt() };
                (next() as i32 as f32 / 2147483648.0) * magnitude
            } else if name.ends_with("_pre.weight") {
                [0.125, 0.25, 0.375, 0.25][i]
            } else if name.ends_with("post.weight") {
                [0.16, 0.24, 0.32, 0.4][i]
            } else if name.ends_with("_res.weight") {
                // A circulant, doubly stochastic residual mix.
                [0.625, 0.1875, 0.125, 0.0625][(i % 4 + 4 - i / 4) % 4]
            } else if name.ends_with(".exp_probs_b") {
                0.5 * (i as f32 - 0.5)
            } else {
                0.95 + 0.01 * (i % 11) as f32
            };
            dst.copy_from_slice(&x.to_le_bytes());
        }
        return out;
    }

    // Fill the codebook indices, signs and sub-block scales directly. Preserve
    // activation variance across widths and exercise the up-projection clamp.
    let scale = match t.tensor_type {
        TensorType::Q8_0 if name.ends_with("embd.weight") => 1.0 / 128.0,
        TensorType::Q8_0 if name == "output.weight" => gain / 384.0,
        TensorType::Q8_0 => gain / 74.0,
        TensorType::IQ3Xxs => gain / 128.0,
        TensorType::IQ2S | TensorType::IQ2Xs => gain / 48.0,
        _ => unreachable!(),
    };
    let nbytes = block_size(t.tensor_type.ggml_type());
    for (i, block) in out.chunks_exact_mut(nbytes).enumerate() {
        let outlier = name.ends_with("ffn_up_exps.weight") && i % t.dimensions[1] as usize == 0;
        let d = if outlier { scale * 64.0 } else { scale };
        block[..2].copy_from_slice(&f32_to_f16_rn(d).to_le_bytes());
        for chunk in block[2..].chunks_exact_mut(8) {
            chunk.copy_from_slice(&next().to_le_bytes());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deepseek_v41_split_inventory() -> Result<()> {
        let fixture = MiniDeepSeekV41::new()?;
        let mut model = LlamaModel::load(fixture.path())?;
        assert_eq!(model.require_deepseek_v41()?, &DeepSeekV41Config::mini());
        assert_eq!(model.gguf.shard_count(), 2);
        let inventory = DeepSeekV41Tensors::from_model(&model)?;
        assert_eq!(inventory.names.len(), model.gguf.tensors.len());
        let plan = model.execution_plan()?;
        assert_eq!(plan.layer_count(), 8);
        assert_eq!(plan.inventory.unique_tensor_count(), inventory.names.len());
        assert_eq!(plan.full_weights.placement("blk.1.engram.embd.weight"), crate::weights::TensorPlacement::HostMmap);
        assert_eq!(model.gguf.tensor_shard_index("blk.3.engram.embd.weight"), Some(0));
        assert_eq!(model.gguf.tensor_shard_index("blk.4.attn_kv.weight"), Some(1));
        assert!(inventory.get("blk.1.attn_idx_q.weight").is_some());
        assert!(inventory.get("blk.1.attn_kv.weight").is_none());
        assert!(inventory.get("blk.2.attn_idx_q.weight").is_none());
        for (name, ty) in [
            ("blk.0.ffn_gate_exps.weight", TensorType::IQ3Xxs),
            ("blk.1.ffn_up_exps.weight", TensorType::IQ2S),
            ("blk.7.ffn_down_exps.weight", TensorType::IQ2Xs),
            ("output.weight", TensorType::Q8_0),
        ] {
            assert_eq!(model.gguf.require_tensor(inventory.name(name))?.tensor_type, ty);
        }
        let name = "blk.7.attn_output_a.weight";
        let tensor = model.gguf.tensors.iter_mut().find(|t| t.name == name).unwrap();
        tensor.dimensions.swap(1, 2);
        let err = DeepSeekV41Tensors::from_model(&model).unwrap_err();
        assert!(err.to_string().contains(name));
        Ok(())
    }
}
