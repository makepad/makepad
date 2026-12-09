#![forbid(unsafe_code)]

//! Signature resolution, text/audio input binding, and numerically stable embedding
//! normalization/blending helpers for [`super::MusicCoCaConditioner`].

use super::eval::PreparedSubgraph;
use super::eval::TensorValue;
use super::flatbuf::{TensorType, TfliteModel};
use super::frontend::AudioFrontendSpec;
use super::{MusicCoCaConfig, MusicCoCaError};
use std::sync::Arc;

pub(super) struct TextBinding {
    pub(super) graph: PreparedSubgraph,
    pub(super) seq_len: usize,
    pub(super) id_dtype: TensorType,
    pub(super) rank1: bool,
    pub(super) ids_slot: usize,
    pub(super) mask_slot: Option<usize>,
    pub(super) mask_dtype: Option<TensorType>,
}

pub(super) struct AudioBinding {
    pub(super) graph: PreparedSubgraph,
    pub(super) frontend: AudioFrontendSpec,
}

pub(super) fn resolve_graph(
    model: &Arc<TfliteModel>,
    explicit_sig: Option<&str>,
    preferred_sigs: &[&str],
) -> Result<PreparedSubgraph, MusicCoCaError> {
    if let Some(key) = explicit_sig {
        return PreparedSubgraph::prepare(Arc::clone(model), Some(key));
    }
    for &cand in preferred_sigs {
        if model.find_signature(cand).is_some() {
            return PreparedSubgraph::prepare(Arc::clone(model), Some(cand));
        }
    }
    PreparedSubgraph::prepare(Arc::clone(model), None)
}

pub(super) fn infer_output_embed_dim(graph: &PreparedSubgraph) -> Result<usize, MusicCoCaError> {
    let out = graph.output_desc(0).ok_or_else(|| {
        MusicCoCaError::InvalidSignature("graph has no output tensor".into())
    })?;
    let dim = *out.shape.last().ok_or_else(|| {
        MusicCoCaError::InvalidSignature("output tensor is scalar, expected embedding vector".into())
    })?;
    if dim == 0 {
        return Err(MusicCoCaError::InvalidSignature("output embedding dim is 0".into()));
    }
    Ok(dim)
}

/// Returns `Some(true)` for mask-like input names, `Some(false)` for token-id-like names,
/// and `None` when the name is absent or ambiguous.
fn classify_text_input_name(name: Option<&str>) -> Option<bool> {
    let lower = name?.to_ascii_lowercase();
    if lower.contains("mask") {
        Some(true)
    } else if lower.contains("id") || lower.contains("token") || lower.contains("text") {
        Some(false)
    } else {
        None
    }
}

pub(super) fn bind_text_graph(
    graph: PreparedSubgraph,
    embed_dim: usize,
    cfg: &MusicCoCaConfig,
) -> Result<TextBinding, MusicCoCaError> {
    let n_in = graph.input_tensors().len();
    if n_in == 0 || n_in > 2 {
        return Err(MusicCoCaError::InvalidSignature(format!(
            "text graph expects 1 or 2 inputs (ids [, mask]), got {n_in}"
        )));
    }
    let (ids_slot, mask_slot) = if n_in == 1 {
        (0usize, None)
    } else {
        let names = graph.input_names();
        let c0 = classify_text_input_name(names.first().map(String::as_str));
        let c1 = classify_text_input_name(names.get(1).map(String::as_str));
        match (c0, c1) {
            (Some(true), Some(true)) => {
                return Err(MusicCoCaError::InvalidSignature(
                    "text graph has two mask inputs and no token IDs input".into(),
                ));
            }
            (Some(true), _) => (1, Some(0)),
            (_, Some(true)) => (0, Some(1)),
            (Some(false), None) => (0, Some(1)),
            (None, Some(false)) => (1, Some(0)),
            (Some(false), Some(false)) | (None, None) => {
                let d0 = graph.input_desc(0).unwrap().dtype;
                let d1 = graph.input_desc(1).unwrap().dtype;
                if matches!(d0, TensorType::Float32 | TensorType::Bool)
                    && matches!(d1, TensorType::Int32 | TensorType::Int64)
                {
                    (1, Some(0))
                } else {
                    (0, Some(1))
                }
            }
        }
    };

    let id_desc = graph.input_desc(ids_slot).unwrap();
    let id_dtype = id_desc.dtype;
    let id_shape = id_desc.shape.clone();
    if !matches!(id_dtype, TensorType::Int32 | TensorType::Int64) {
        return Err(MusicCoCaError::InvalidSignature(format!(
            "text graph token IDs input (slot {ids_slot}) dtype {id_dtype:?} unsupported (expected Int32/Int64)"
        )));
    }
    let (rank1, inferred_seq) = match id_shape.as_slice() {
        [t] if *t > 0 => (true, *t),
        [1, t] if *t > 0 => (false, *t),
        other => {
            return Err(MusicCoCaError::InvalidSignature(format!(
                "text graph token IDs shape {other:?} unsupported (expected [T] or [1, T])"
            )));
        }
    };
    let seq_len = cfg.text_seq_len.unwrap_or(inferred_seq);
    if seq_len == 0 || seq_len != inferred_seq {
        return Err(MusicCoCaError::InvalidSignature(format!(
            "configured text_seq_len {seq_len} mismatches graph input seq_len {inferred_seq}"
        )));
    }
    let mask_dtype = if let Some(ms) = mask_slot {
        let mask_desc = graph.input_desc(ms).unwrap();
        if mask_desc.shape != id_shape {
            return Err(MusicCoCaError::InvalidSignature(format!(
                "text graph mask shape {:?} != ids shape {:?}",
                mask_desc.shape, id_shape
            )));
        }
        if !matches!(
            mask_desc.dtype,
            TensorType::Int32 | TensorType::Int64 | TensorType::Float32 | TensorType::Bool
        ) {
            return Err(MusicCoCaError::InvalidSignature(format!(
                "unsupported text mask dtype {:?}",
                mask_desc.dtype
            )));
        }
        Some(mask_desc.dtype)
    } else {
        None
    };
    validate_embedding_output(&graph, embed_dim, "text")?;
    Ok(TextBinding {
        graph,
        seq_len,
        id_dtype,
        rank1,
        ids_slot,
        mask_slot,
        mask_dtype,
    })
}

pub(super) fn bind_audio_graph(
    graph: PreparedSubgraph,
    embed_dim: usize,
    cfg: &MusicCoCaConfig,
) -> Result<AudioBinding, MusicCoCaError> {
    if graph.input_tensors().len() != 1 {
        return Err(MusicCoCaError::InvalidSignature(format!(
            "audio graph expects 1 input tensor, got {}",
            graph.input_tensors().len()
        )));
    }
    let in0 = graph.input_desc(0).unwrap();
    if in0.dtype != TensorType::Float32 {
        return Err(MusicCoCaError::InvalidSignature(format!(
            "audio graph input dtype {:?} unsupported (expected Float32)",
            in0.dtype
        )));
    }
    let frontend = if let Some(explicit) = cfg.audio_frontend.clone() {
        explicit
    } else {
        match in0.shape.as_slice() {
            [t] if *t > 0 => AudioFrontendSpec::Waveform {
                sample_rate_hz: cfg.audio_sample_rate_hz,
                expected_samples: *t,
                rank1: true,
            },
            [1, t] if *t > 0 => AudioFrontendSpec::Waveform {
                sample_rate_hz: cfg.audio_sample_rate_hz,
                expected_samples: *t,
                rank1: false,
            },
            [1, frames, mels] if *frames > 0 && *mels > 0 => {
                AudioFrontendSpec::default_log_mel(cfg.audio_sample_rate_hz, *frames, *mels, false)
            }
            [1, frames, mels, 1] if *frames > 0 && *mels > 0 => {
                AudioFrontendSpec::default_log_mel(cfg.audio_sample_rate_hz, *frames, *mels, true)
            }
            other => {
                return Err(MusicCoCaError::InvalidSignature(format!(
                    "unrecognized audio graph input shape {other:?}"
                )));
            }
        }
    };
    frontend.validate_against_shape(&in0.shape)?;
    validate_embedding_output(&graph, embed_dim, "audio")?;
    Ok(AudioBinding { graph, frontend })
}

fn validate_embedding_output(
    graph: &PreparedSubgraph,
    embed_dim: usize,
    label: &str,
) -> Result<(), MusicCoCaError> {
    let out0 = graph.output_desc(0).ok_or_else(|| {
        MusicCoCaError::InvalidSignature(format!("{label} graph has no output tensor"))
    })?;
    if !matches!(
        out0.dtype,
        TensorType::Float32 | TensorType::Float16 | TensorType::BFloat16
    ) {
        return Err(MusicCoCaError::InvalidSignature(format!(
            "{label} graph output dtype {:?} unsupported (expected float)",
            out0.dtype
        )));
    }
    let shape_ok = match out0.shape.as_slice() {
        [d] | [1, d] => *d == embed_dim,
        _ => false,
    };
    if !shape_ok {
        return Err(MusicCoCaError::InvalidSignature(format!(
            "{label} graph output shape {:?} does not match expected [{embed_dim}] or [1, {embed_dim}]",
            out0.shape
        )));
    }
    Ok(())
}

pub(super) fn extract_and_normalize_embedding(
    out_opt: Option<&TensorValue>,
    embed_dim: usize,
    who: &str,
) -> Result<Vec<f32>, MusicCoCaError> {
    let out = out_opt.ok_or_else(|| MusicCoCaError::EvalError(format!("{who}: missing output")))?;
    let vals = out.as_f32()?;
    if vals.len() != embed_dim {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "{who}: produced {} floats, expected {embed_dim}",
            vals.len()
        )));
    }
    let mut emb = vals.to_vec();
    l2_normalize_checked(&mut emb, who)?;
    Ok(emb)
}

/// Scale-invariant weighted linear combination in `f64` followed by L2 normalization.
pub(super) fn blend_embeddings_f64(weighted: &[(&[f32], f32)]) -> Result<Vec<f32>, MusicCoCaError> {
    if weighted.is_empty() {
        return Err(MusicCoCaError::EvalError("cannot blend empty style list".into()));
    }
    let dim = weighted[0].0.len();
    if dim == 0 {
        return Err(MusicCoCaError::ShapeMismatch("blend embedding dim is 0".into()));
    }
    let mut max_w = 0.0f64;
    for &(emb, weight) in weighted {
        if !weight.is_finite() {
            return Err(MusicCoCaError::NumericError("blend weight is non-finite".into()));
        }
        if emb.len() != dim {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "blend embedding dim {} != {dim}",
                emb.len()
            )));
        }
        if emb.iter().any(|v| !v.is_finite()) {
            return Err(MusicCoCaError::NumericError("blend embedding has non-finite value".into()));
        }
        max_w = max_w.max(f64::from(weight.abs()));
    }
    if max_w == 0.0 {
        return Err(MusicCoCaError::NumericError("blend weights are all zero".into()));
    }
    let mut acc = vec![0.0f64; dim];
    for &(emb, weight) in weighted {
        if weight == 0.0 {
            continue;
        }
        let w = f64::from(weight) / max_w;
        for (a, &v) in acc.iter_mut().zip(emb) {
            *a += w * f64::from(v);
        }
    }
    let mut max_abs = 0.0f64;
    for &x in &acc {
        if !x.is_finite() {
            return Err(MusicCoCaError::NumericError("blended embedding overflowed".into()));
        }
        max_abs = max_abs.max(x.abs());
    }
    if max_abs <= 1e-30 {
        return Err(MusicCoCaError::NumericError("blended embedding: zero-norm embedding".into()));
    }
    let scaled_sq: f64 = acc.iter().map(|&x| { let s = x / max_abs; s * s }).sum();
    let norm = max_abs * scaled_sq.sqrt();
    if !norm.is_finite() || norm <= 1e-8 {
        return Err(MusicCoCaError::NumericError("blended embedding: zero-norm embedding".into()));
    }
    let inv = 1.0 / norm;
    Ok(acc.into_iter().map(|x| (x * inv) as f32).collect())
}

pub(super) fn l2_normalize_checked(v: &mut [f32], who: &str) -> Result<(), MusicCoCaError> {
    let mut max_abs = 0.0f64;
    for &x in v.iter() {
        if !x.is_finite() {
            return Err(MusicCoCaError::NumericError(format!("{who}: non-finite embedding")));
        }
        max_abs = max_abs.max(f64::from(x.abs()));
    }
    if max_abs <= 1e-30 {
        return Err(MusicCoCaError::NumericError(format!("{who}: zero-norm embedding")));
    }
    let scaled_sq: f64 = v
        .iter()
        .map(|&x| {
            let s = f64::from(x) / max_abs;
            s * s
        })
        .sum();
    let norm = max_abs * scaled_sq.sqrt();
    if !norm.is_finite() || norm <= 1e-8 {
        return Err(MusicCoCaError::NumericError(format!("{who}: zero-norm embedding")));
    }
    let inv = 1.0 / norm;
    for x in v.iter_mut() {
        *x = (f64::from(*x) * inv) as f32;
    }
    Ok(())
}
