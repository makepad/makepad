use super::gguf_meta::{optional_u32, required_f32, required_u32, required_u32_per_layer};
use crate::error::{LlamaError, Result};
use crate::gguf::{GgufFile, GgufValue};
use std::ops::RangeInclusive;

/// Limits on file metadata, far above any released model. They are checked
/// before a count sizes an allocation, and small enough that products of a
/// few of them stay inside `u64`.
pub(crate) const MAX_LAYERS: u64 = 1 << 10;
pub(crate) const MAX_WIDTH: u64 = 1 << 20;
const MAX_CONTEXT: u64 = 1 << 22;

/// Fails on the first `(name, value, allowed)` that is out of range.
pub(crate) fn check_ranges<'a>(
    model: &str,
    values: impl IntoIterator<Item = (&'a str, u64, RangeInclusive<u64>)>,
) -> Result<()> {
    for (name, value, allowed) in values {
        if !allowed.contains(&value) {
            return Err(LlamaError::format(format!(
                "{model} {name} is {value}, outside {}..={}",
                allowed.start(),
                allowed.end()
            )));
        }
    }
    Ok(())
}

/// The attention shape of one Gemma 4 layer class.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gemma4RopeClass {
    /// Width of one query, key and value head.
    pub head_dim: u32,
    pub freq_base: f32,
    /// Trailing keys a query sees; `None` for the global layers.
    pub window: Option<u32>,
}

/// Hyperparameters of a `gemma4` GGUF: the dense per-layer-embedding models
/// (E2B/E4B) and the mixture-of-experts one (26B-A4B).
#[derive(Clone, Debug, PartialEq)]
pub struct Gemma4Config {
    pub block_count: u32,
    pub context_length: u32,
    pub embedding_length: u32,
    pub feed_forward_length: u32,
    pub head_count: u32,
    /// Key/value heads per layer.
    pub head_count_kv: Vec<u32>,
    pub rms_epsilon: f32,
    /// `true` for the layers that attend over a sliding window.
    pub sliding: Vec<bool>,
    pub sliding_class: Gemma4RopeClass,
    pub global_class: Gemma4RopeClass,
    /// Trailing layers that read the keys and values of an earlier layer.
    pub shared_kv_layers: u32,
    /// Per-layer input width; 0 when the model has no per-layer embeddings.
    pub per_layer_embedding_length: u32,
    pub final_logit_softcap: Option<f32>,
    pub expert_count: u32,
    pub expert_used_count: u32,
    pub expert_feed_forward_length: u32,
}

impl Gemma4Config {
    pub fn from_gguf(gguf: &GgufFile) -> Result<Self> {
        let u32_key = |suffix: &str| required_u32(gguf, &format!("gemma4.{suffix}"));
        let u32_or_zero = |suffix: &str| -> Result<u32> {
            let key = format!("gemma4.{suffix}");
            match gguf.get_value(&key) {
                None => Ok(0),
                Some(_) => required_u32(gguf, &key),
            }
        };
        let block_count = u32_key("block_count")?;
        check_ranges("gemma4", [("block_count", block_count.into(), 1..=MAX_LAYERS)])?;
        // A scalar means the same count in every layer.
        let per_layer = |suffix: &str| -> Result<Vec<u32>> {
            let key = format!("gemma4.{suffix}");
            match optional_u32(gguf, &key) {
                Some(n) => Ok(vec![n; block_count as usize]),
                None => required_u32_per_layer(gguf, &key, block_count as usize),
            }
        };
        let final_logit_softcap = match gguf.get_value("gemma4.final_logit_softcapping") {
            None => None,
            Some(_) => Some(required_f32(gguf, "gemma4.final_logit_softcapping")?),
        };
        let class = |suffix: &str, window| -> Result<Gemma4RopeClass> {
            let head_dim = u32_key(&format!("attention.key_length{suffix}"))?;
            for key in ["attention.value_length", "rope.dimension_count"] {
                let got = u32_key(&format!("{key}{suffix}"))?;
                if got != head_dim {
                    return Err(LlamaError::format(format!(
                        "gemma4.{key}{suffix} is {got}, expected the key length {head_dim}"
                    )));
                }
            }
            Ok(Gemma4RopeClass {
                head_dim,
                freq_base: required_f32(gguf, &format!("gemma4.rope.freq_base{suffix}"))?,
                window,
            })
        };
        let sliding_window = u32_key("attention.sliding_window")?;
        let config = Self {
            block_count,
            context_length: u32_key("context_length")?,
            embedding_length: u32_key("embedding_length")?,
            feed_forward_length: u32_key("feed_forward_length")?,
            head_count: u32_key("attention.head_count")?,
            head_count_kv: per_layer("attention.head_count_kv")?,
            rms_epsilon: required_f32(gguf, "gemma4.attention.layer_norm_rms_epsilon")?,
            sliding: required_u32_per_layer(gguf, "gemma4.attention.sliding_window_pattern", block_count as usize)?
                .into_iter()
                .map(|flag| flag != 0)
                .collect(),
            sliding_class: class("_swa", Some(sliding_window))?,
            global_class: class("", None)?,
            shared_kv_layers: u32_or_zero("attention.shared_kv_layers")?,
            per_layer_embedding_length: u32_or_zero("embedding_length_per_layer_input")?,
            final_logit_softcap,
            expert_count: u32_or_zero("expert_count")?,
            expert_used_count: u32_or_zero("expert_used_count")?,
            expert_feed_forward_length: u32_or_zero("expert_feed_forward_length")?,
        };
        if let Some(GgufValue::Array(_)) = gguf.get_value("gemma4.feed_forward_length") {
            return Err(LlamaError::unsupported("gemma4 per-layer feed-forward widths"));
        }
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        let fail = |message: String| Err(LlamaError::format(format!("gemma4 config: {message}")));
        let window = self.sliding_class.window.unwrap_or(0);
        check_ranges("gemma4", [
            ("block_count", self.block_count.into(), 1..=MAX_LAYERS),
            ("context_length", self.context_length.into(), 1..=MAX_CONTEXT),
            ("embedding_length", self.embedding_length.into(), 1..=MAX_WIDTH),
            ("feed_forward_length", self.feed_forward_length.into(), 1..=MAX_WIDTH),
            ("attention.head_count", self.head_count.into(), 1..=MAX_WIDTH),
            ("attention.key_length", self.global_class.head_dim.into(), 1..=MAX_WIDTH),
            ("attention.key_length_swa", self.sliding_class.head_dim.into(), 1..=MAX_WIDTH),
            ("attention.sliding_window", window.into(), 1..=i32::MAX as u64),
            ("embedding_length_per_layer_input", self.per_layer_embedding_length.into(), 0..=MAX_WIDTH),
            ("expert_count", self.expert_count.into(), 0..=MAX_WIDTH),
            ("expert_feed_forward_length", self.expert_feed_forward_length.into(), 0..=MAX_WIDTH),
        ])?;
        // The widths of whole projections.
        for (name, count, width) in [
            ("query width", self.head_count, self.global_class.head_dim),
            ("windowed query width", self.head_count, self.sliding_class.head_dim),
            ("per-layer input width", self.block_count, self.per_layer_embedding_length),
        ] {
            if count.checked_mul(width).is_none_or(|total| u64::from(total) > MAX_WIDTH) {
                return fail(format!("{name} {count} x {width} is too large"));
            }
        }
        for (name, value) in [
            ("layer_norm_rms_epsilon", self.rms_epsilon),
            ("rope.freq_base", self.global_class.freq_base),
            ("rope.freq_base_swa", self.sliding_class.freq_base),
            ("final_logit_softcapping", self.final_logit_softcap.unwrap_or(1.0)),
        ] {
            if !value.is_finite() || value <= 0.0 {
                return fail(format!("{name} is {value}"));
            }
        }
        for (name, dim) in [
            ("key_length", self.global_class.head_dim),
            ("key_length_swa", self.sliding_class.head_dim),
        ] {
            if dim % 2 != 0 {
                return fail(format!("attention.{name} {dim} is odd"));
            }
        }
        let layers = self.block_count as usize;
        if self.head_count_kv.len() != layers || self.sliding.len() != layers {
            return fail(format!(
                "{} key/value head counts and {} window flags for {layers} layers",
                self.head_count_kv.len(),
                self.sliding.len()
            ));
        }
        if let Some(&n) = self.head_count_kv.iter().find(|&&n| n == 0 || self.head_count % n != 0) {
            return fail(format!("{} query heads do not divide over {n} key/value heads", self.head_count));
        }
        if self.is_moe() {
            if self.expert_used_count == 0 || self.expert_used_count > self.expert_count {
                return fail(format!(
                    "expert_used_count {} is outside 1..={}",
                    self.expert_used_count, self.expert_count
                ));
            }
            if self.expert_feed_forward_length == 0 {
                return fail("expert_feed_forward_length must be positive".into());
            }
        }
        if self.shared_kv_layers >= self.block_count {
            return fail(format!("{} of {layers} layers share keys", self.shared_kv_layers));
        }
        for layer in self.own_kv_layers()..layers {
            let source = self.kv_source_layer(layer)?;
            if self.head_count_kv[source] != self.head_count_kv[layer] {
                return fail(format!("layer {layer} cannot read the keys of layer {source}"));
            }
        }
        Ok(())
    }

    pub fn is_moe(&self) -> bool {
        self.expert_count > 0
    }

    pub fn has_per_layer_embeddings(&self) -> bool {
        self.per_layer_embedding_length > 0
    }

    /// Whether a file may leave out the value projection of `layer`, whose
    /// values are then its unnormalized keys: only the global layers of the
    /// mixture model do.
    pub fn values_may_be_keys(&self, layer: usize) -> bool {
        self.is_moe() && !self.sliding[layer]
    }

    pub fn class(&self, layer: usize) -> &Gemma4RopeClass {
        if self.sliding[layer] { &self.sliding_class } else { &self.global_class }
    }

    /// Leading layers that compute their own keys and values.
    pub fn own_kv_layers(&self) -> usize {
        (self.block_count - self.shared_kv_layers) as usize
    }

    /// The layer whose keys and values `layer` attends over: itself, or the
    /// last layer of the same class that computes its own.
    pub fn kv_source_layer(&self, layer: usize) -> Result<usize> {
        let own = self.own_kv_layers();
        if layer < own {
            return Ok(layer);
        }
        (0..own).rev().find(|&i| self.sliding[i] == self.sliding[layer]).ok_or_else(|| {
            LlamaError::format(format!("gemma4 layer {layer} has no earlier layer of its class to share keys with"))
        })
    }
}
