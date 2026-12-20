use crate::error::{LlamaError, Result};
use crate::gguf::{GgufFile, GgufValue};

use super::gguf_meta::{required_f32, required_u32, required_u32_array};

const NEXTN_PREDICT_LAYERS_KEY: &str = "qwen35moe.nextn_predict_layers";

#[derive(Clone, Debug)]
pub struct Qwen35MoeConfig {
    pub block_count: u32,
    pub context_length: u32,
    pub embedding_length: u32,
    pub attention_head_count: u32,
    pub attention_head_count_kv: u32,
    pub attention_key_length: u32,
    pub attention_value_length: u32,
    pub rope_dimension_count: u32,
    pub rope_dimension_sections: Vec<u32>,
    pub rope_freq_base: f32,
    pub attention_layer_norm_rms_epsilon: f32,
    pub expert_count: u32,
    pub expert_used_count: u32,
    pub expert_feed_forward_length: u32,
    pub expert_shared_feed_forward_length: u32,
    pub ssm_conv_kernel: u32,
    pub ssm_state_size: u32,
    pub ssm_group_count: u32,
    pub ssm_time_step_rank: u32,
    pub ssm_inner_size: u32,
    pub full_attention_interval: u32,
    /// Trailing multi-token-prediction (MTP/draft) blocks carrying
    /// `blk.N.nextn.*` tensors. Not part of the main forward pass; the main
    /// network is the first `block_count - nextn_predict_layers` blocks.
    pub nextn_predict_layers: u32,
}

impl Qwen35MoeConfig {
    /// Blocks executed by the main forward pass (excludes trailing MTP draft
    /// blocks). Revalidates `nextn_predict_layers < block_count`.
    pub fn main_block_count(&self) -> Result<u32> {
        validate_layer_counts(self.block_count, self.nextn_predict_layers)
    }

    /// True if `tensor_name` belongs to one of the trailing MTP draft blocks
    /// (`blk.<idx>.*` with `idx >= main_block_count`). Useful for classifying
    /// MTP tensors as `TensorPlacement::Skip` when speculative drafting is off.
    pub fn is_mtp_tensor(&self, tensor_name: &str) -> Result<bool> {
        let main_blocks = self.main_block_count()?;
        if self.nextn_predict_layers == 0 {
            return Ok(false);
        }
        let Some(rest) = tensor_name.strip_prefix("blk.") else {
            return Ok(false);
        };
        let Some((idx_str, _)) = rest.split_once('.') else {
            return Ok(false);
        };
        let Ok(idx) = idx_str.parse::<u32>() else {
            return Ok(false);
        };
        Ok(idx >= main_blocks)
    }

    pub fn from_gguf(gguf: &GgufFile) -> Result<Self> {
        let block_count = required_u32(gguf, "qwen35moe.block_count")?;
        let nextn_predict_layers = optional_nextn_predict_layers(gguf)?;
        validate_layer_counts(block_count, nextn_predict_layers)?;
        Ok(Self {
            block_count,
            context_length: required_u32(gguf, "qwen35moe.context_length")?,
            embedding_length: required_u32(gguf, "qwen35moe.embedding_length")?,
            attention_head_count: required_u32(gguf, "qwen35moe.attention.head_count")?,
            attention_head_count_kv: required_u32(gguf, "qwen35moe.attention.head_count_kv")?,
            attention_key_length: required_u32(gguf, "qwen35moe.attention.key_length")?,
            attention_value_length: required_u32(gguf, "qwen35moe.attention.value_length")?,
            rope_dimension_count: required_u32(gguf, "qwen35moe.rope.dimension_count")?,
            rope_dimension_sections: required_u32_array(gguf, "qwen35moe.rope.dimension_sections")?,
            rope_freq_base: required_f32(gguf, "qwen35moe.rope.freq_base")?,
            attention_layer_norm_rms_epsilon: required_f32(
                gguf,
                "qwen35moe.attention.layer_norm_rms_epsilon",
            )?,
            expert_count: required_u32(gguf, "qwen35moe.expert_count")?,
            expert_used_count: required_u32(gguf, "qwen35moe.expert_used_count")?,
            expert_feed_forward_length: required_u32(gguf, "qwen35moe.expert_feed_forward_length")?,
            expert_shared_feed_forward_length: required_u32(
                gguf,
                "qwen35moe.expert_shared_feed_forward_length",
            )?,
            ssm_conv_kernel: required_u32(gguf, "qwen35moe.ssm.conv_kernel")?,
            ssm_state_size: required_u32(gguf, "qwen35moe.ssm.state_size")?,
            ssm_group_count: required_u32(gguf, "qwen35moe.ssm.group_count")?,
            ssm_time_step_rank: required_u32(gguf, "qwen35moe.ssm.time_step_rank")?,
            ssm_inner_size: required_u32(gguf, "qwen35moe.ssm.inner_size")?,
            full_attention_interval: required_u32(gguf, "qwen35moe.full_attention_interval")?,
            nextn_predict_layers,
        })
    }
}

fn optional_nextn_predict_layers(gguf: &GgufFile) -> Result<u32> {
    let Some(value) = gguf.get_value(NEXTN_PREDICT_LAYERS_KEY) else {
        return Ok(0);
    };
    value_to_u32(value)
}

fn value_to_u32(value: &GgufValue) -> Result<u32> {
    match value {
        GgufValue::Uint8(v) => Ok(u32::from(*v)),
        GgufValue::Int8(v) => u32::try_from(*v).map_err(|_| out_of_range(value)),
        GgufValue::Uint16(v) => Ok(u32::from(*v)),
        GgufValue::Int16(v) => u32::try_from(*v).map_err(|_| out_of_range(value)),
        GgufValue::Uint32(v) => Ok(*v),
        GgufValue::Uint64(v) => u32::try_from(*v).map_err(|_| out_of_range(value)),
        GgufValue::Int32(v) => u32::try_from(*v).map_err(|_| out_of_range(value)),
        GgufValue::Int64(v) => u32::try_from(*v).map_err(|_| out_of_range(value)),
        other => Err(LlamaError::format(format!(
            "gguf key '{}' has type {}, expected integral scalar",
            NEXTN_PREDICT_LAYERS_KEY,
            other.value_type().name()
        ))),
    }
}

fn out_of_range(value: &GgufValue) -> LlamaError {
    LlamaError::format(format!(
        "gguf key '{}' value is outside the u32 range (type {})",
        NEXTN_PREDICT_LAYERS_KEY,
        value.value_type().name()
    ))
}

fn validate_layer_counts(block_count: u32, nextn_predict_layers: u32) -> Result<u32> {
    if nextn_predict_layers >= block_count {
        return Err(LlamaError::format(format!(
            "qwen35moe.nextn_predict_layers {} must be less than qwen35moe.block_count {}",
            nextn_predict_layers, block_count
        )));
    }
    Ok(block_count - nextn_predict_layers)
}

#[cfg(test)]
mod tests {
    use super::{value_to_u32, Qwen35MoeConfig, NEXTN_PREDICT_LAYERS_KEY};
    use crate::error::LlamaError;
    use crate::gguf::{GgufFile, GgufValue};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Clone)]
    enum TestValue {
        U32(u32),
        I32(i32),
        U64(u64),
        I64(i64),
        F32(f32),
        U32Array(Vec<u32>),
    }

    struct TempGguf(PathBuf);

    impl Drop for TempGguf {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn push_str(buf: &mut Vec<u8>, value: &str) {
        buf.extend_from_slice(&(value.len() as u64).to_le_bytes());
        buf.extend_from_slice(value.as_bytes());
    }

    fn encode_gguf(kvs: &[(&str, TestValue)]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"GGUF");
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&0i64.to_le_bytes());
        buf.extend_from_slice(&(kvs.len() as i64).to_le_bytes());
        for (key, value) in kvs {
            push_str(&mut buf, key);
            match value {
                TestValue::U32(v) => {
                    buf.extend_from_slice(&4i32.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                TestValue::I32(v) => {
                    buf.extend_from_slice(&5i32.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                TestValue::F32(v) => {
                    buf.extend_from_slice(&6i32.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                TestValue::U32Array(values) => {
                    buf.extend_from_slice(&9i32.to_le_bytes());
                    buf.extend_from_slice(&4i32.to_le_bytes());
                    buf.extend_from_slice(&(values.len() as u64).to_le_bytes());
                    for item in values {
                        buf.extend_from_slice(&item.to_le_bytes());
                    }
                }
                TestValue::U64(v) => {
                    buf.extend_from_slice(&10i32.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                TestValue::I64(v) => {
                    buf.extend_from_slice(&11i32.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        buf
    }

    fn required_qwen35moe_kvs(block_count: u32) -> Vec<(&'static str, TestValue)> {
        vec![
            ("qwen35moe.block_count", TestValue::U32(block_count)),
            ("qwen35moe.context_length", TestValue::U32(4096)),
            ("qwen35moe.embedding_length", TestValue::U32(2048)),
            ("qwen35moe.attention.head_count", TestValue::U32(16)),
            ("qwen35moe.attention.head_count_kv", TestValue::U32(2)),
            ("qwen35moe.attention.key_length", TestValue::U32(128)),
            ("qwen35moe.attention.value_length", TestValue::U32(128)),
            ("qwen35moe.rope.dimension_count", TestValue::U32(64)),
            (
                "qwen35moe.rope.dimension_sections",
                TestValue::U32Array(vec![16, 24, 24, 0]),
            ),
            ("qwen35moe.rope.freq_base", TestValue::F32(1_000_000.0)),
            (
                "qwen35moe.attention.layer_norm_rms_epsilon",
                TestValue::F32(1.0e-6),
            ),
            ("qwen35moe.expert_count", TestValue::U32(256)),
            ("qwen35moe.expert_used_count", TestValue::U32(8)),
            ("qwen35moe.expert_feed_forward_length", TestValue::U32(512)),
            (
                "qwen35moe.expert_shared_feed_forward_length",
                TestValue::U32(512),
            ),
            ("qwen35moe.ssm.conv_kernel", TestValue::U32(4)),
            ("qwen35moe.ssm.state_size", TestValue::U32(128)),
            ("qwen35moe.ssm.group_count", TestValue::U32(16)),
            ("qwen35moe.ssm.time_step_rank", TestValue::U32(32)),
            ("qwen35moe.ssm.inner_size", TestValue::U32(4096)),
            ("qwen35moe.full_attention_interval", TestValue::U32(4)),
        ]
    }

    fn parse_qwen35moe(
        block_count: u32,
        nextn: Option<TestValue>,
    ) -> Result<Qwen35MoeConfig, LlamaError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut kvs = required_qwen35moe_kvs(block_count);
        if let Some(value) = nextn {
            kvs.push((NEXTN_PREDICT_LAYERS_KEY, value));
        }
        let bytes = encode_gguf(&kvs);
        let path = std::env::temp_dir().join(format!(
            "makepad-llama-qwen35moe-nextn-{}-{}.gguf",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, bytes).expect("write hermetic gguf");
        let _temp = TempGguf(path.clone());
        Qwen35MoeConfig::from_gguf(&GgufFile::open(&path)?)
    }

    fn format_err(err: LlamaError) -> String {
        match err {
            LlamaError::Format(msg) => msg,
            other => panic!("expected format error, got {other:?}"),
        }
    }

    #[test]
    fn nextn_absent_defaults_to_zero() {
        let cfg = parse_qwen35moe(40, None).expect("absent nextn should parse");
        assert_eq!(cfg.nextn_predict_layers, 0);
        assert_eq!(cfg.main_block_count().unwrap(), 40);
        assert!(!cfg.is_mtp_tensor("blk.39.attn_norm.weight").unwrap());
    }

    #[test]
    fn nextn_one_parses_and_classifies_mtp_tensors() {
        let cfg = parse_qwen35moe(41, Some(TestValue::U32(1))).expect("valid MoE 41/1");
        assert_eq!(cfg.block_count, 41);
        assert_eq!(cfg.nextn_predict_layers, 1);
        assert_eq!(cfg.main_block_count().unwrap(), 40);
        assert!(cfg.is_mtp_tensor("blk.40.nextn.enorm.weight").unwrap());
        assert!(cfg.is_mtp_tensor("blk.40.ffn_down_exps.weight").unwrap());
        assert!(!cfg.is_mtp_tensor("blk.39.attn_norm.weight").unwrap());
        assert!(!cfg.is_mtp_tensor("token_embd.weight").unwrap());
    }

    #[test]
    fn nextn_equal_or_greater_than_block_count_is_rejected() {
        let msg = format_err(parse_qwen35moe(41, Some(TestValue::U32(41))).unwrap_err());
        assert!(
            msg.contains("qwen35moe.nextn_predict_layers 41")
                && msg.contains("must be less than")
                && msg.contains("qwen35moe.block_count 41"),
            "{msg}"
        );
        let msg = format_err(parse_qwen35moe(41, Some(TestValue::U32(42))).unwrap_err());
        assert!(msg.contains("qwen35moe.nextn_predict_layers 42"), "{msg}");
    }

    #[test]
    fn nextn_wrong_type_or_out_of_range_is_rejected() {
        let msg = format_err(parse_qwen35moe(41, Some(TestValue::F32(1.0))).unwrap_err());
        assert!(
            msg.contains(NEXTN_PREDICT_LAYERS_KEY)
                && msg.contains("f32")
                && msg.contains("expected integral scalar"),
            "{msg}"
        );
        for value in [
            TestValue::I32(-1),
            TestValue::I64(-1),
            TestValue::U64(u64::from(u32::MAX) + 1),
        ] {
            let msg = format_err(parse_qwen35moe(41, Some(value)).unwrap_err());
            assert!(msg.contains("outside the u32 range"), "{msg}");
        }
        assert_eq!(value_to_u32(&GgufValue::Uint16(1)).unwrap(), 1);
    }
}
