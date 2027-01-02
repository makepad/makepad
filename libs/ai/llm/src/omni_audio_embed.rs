//! MiniCPM-o Thinker input. The audit stream has one `<|audio|>` per
//! projected row, so cache rows, rotary positions and the audit cursor agree.
//! See [`crate::LlamaSession::prefill_slot_audio_embeddings`].

use crate::runtime::{HybridDecodeBatchLayout, HybridDecodeSpec, HybridHiddenCarrySpec, ProbeInputKind};
use crate::slots::PrefillKvWindow;
use crate::{GgufArray, LlamaError, LlamaModel, LlamaSession, LoadedGgufWeights, Result};
use makepad_ai_loader::quant::get_rows_ggml_bytes_cpu_into;

/// FC duplex audio marker. The processor's `<|audio_pad|>` is a different ID.
pub const AUDIO_PLACEHOLDER: &str = "<|audio|>";

impl LlamaSession {
    /// Feed an audio-only FC duplex stream into one Thinker slot. Each
    /// `<|audio|>` ID (248096) in `tokens` takes the next projected 2048-float
    /// row from `audio`. All other IDs are ordinary token embedding lookups.
    /// Advance the slot and RoPE cursors by `tokens.len()` and keep those
    /// same IDs for [`Self::capture_shared_prefix`]. Bind snapshot identity
    /// to the actual recording, since different audio can have identical IDs.
    ///
    /// Returns the last input position's logits. With `last_hidden`, also
    /// copies that position's normalized LM-head input. For spoken-token
    /// conditioning pass the decoded ID as `&[id]` and an empty audio slice.
    pub fn prefill_slot_audio_embeddings(
        &mut self,
        lane: usize,
        kv_base: usize,
        state_row: usize,
        start: usize,
        tokens: &[i32],
        mut audio: &[f32],
        last_hidden: Option<&mut [f32]>,
    ) -> Result<Vec<f32>> {
        let shape = self.audio.as_ref()
            .ok_or_else(|| LlamaError::unsupported("expected an audio Thinker without a draft head"))?.shape;
        if lane >= self.slot_count() || state_row >= self.recurrent_arena_rows() {
            return Err(LlamaError::format("audio prefill slot or state row is outside the session"));
        }
        // Validate the entire sequence before updating any recurrent state.
        if tokens.len() > self.max_context().saturating_sub(start) {
            return Err(LlamaError::format("audio prefill exceeds slot capacity"));
        }
        shape.validate(tokens, self.vocab().len(), audio, last_hidden.as_deref())?;
        let mut offset = 0;
        while tokens.len() - offset > shape.capacity {
            let chunk = &tokens[offset..offset + shape.capacity];
            self.prefill_audio_batch(kv_base, state_row, start + offset, chunk, &mut audio, None)?;
            offset += shape.capacity;
        }
        self.prefill_audio_batch(kv_base, state_row, start + offset, &tokens[offset..], &mut audio, last_hidden)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AudioShape {
    marker: i32,
    width: usize,
    pub capacity: usize,
}

impl AudioShape {
    pub fn from_model(model: &LlamaModel, capacity: usize) -> Option<Self> {
        let cfg = model.qwen35moe.as_ref()?;
        let GgufArray::String(pieces) = model.gguf.get_value("tokenizer.ggml.tokens")?.as_array()? else {
            return None;
        };
        let marker = pieces.iter().rposition(|p| p.as_bytes() == AUDIO_PLACEHOLDER.as_bytes())?;
        Some(Self { marker: i32::try_from(marker).ok()?, width: cfg.embedding_length as usize, capacity })
    }

    pub fn bytes(self) -> Result<usize> {
        self.width.checked_mul(self.capacity).and_then(|n| n.checked_mul(4))
            .ok_or_else(|| LlamaError::format("audio embedding batch size overflows"))
    }

    pub fn validate(self, tokens: &[i32], vocab: usize, audio: &[f32], hidden: Option<&[f32]>) -> Result<()> {
        if tokens.is_empty() || tokens.iter().any(|&id| id < 0 || id as usize >= vocab) {
            return Err(LlamaError::format("invalid audio prefill token sequence"));
        }
        let rows = tokens.iter().filter(|&&id| id == self.marker).count();
        if self.width == 0 || rows.checked_mul(self.width) != Some(audio.len()) {
            return Err(LlamaError::format(format!(
                "expected {rows} audio rows of width {}, got {} values", self.width, audio.len()
            )));
        }
        if hidden.is_some_and(|dst| dst.len() != self.width) {
            return Err(LlamaError::format("audio hidden output width mismatch"));
        }
        if audio.iter().any(|v| !v.is_finite()) {
            return Err(LlamaError::format("nonfinite audio embedding"));
        }
        Ok(())
    }
}

pub(crate) struct AudioPrefill {
    pub shape: AudioShape,
    pub tapped: HybridDecodeSpec,
    pub layout: HybridDecodeBatchLayout,
    pub rows: Vec<f32>,
}

impl AudioPrefill {
    pub fn new(shape: AudioShape, embeddings: &HybridDecodeSpec) -> Result<Box<Self>> {
        // HybridDecodeRun.hidden is before the final RMSNorm. The carry is
        // exactly the input of the LM head, including the learned norm scale.
        let mut tapped = embeddings.clone();
        tapped.hidden_carry = Some(HybridHiddenCarrySpec {
            tensor_name: "hybrid_cache.audio_hidden".into(),
            hidden_size: shape.width as u32,
        });
        let capacity = shape.capacity;
        let mut layout = HybridDecodeBatchLayout::from_contiguous_positions_and_outputs(&[0], 1, &[0])?;
        layout.positions.reserve(capacity);
        layout.attention_write_indices.reserve(capacity);
        layout.hidden_write_rows.reserve(capacity);
        Ok(Box::new(Self {
            shape, tapped, layout, rows: Vec::with_capacity(shape.bytes()? / 4),
        }))
    }

    // Consume only this chunk's acoustic rows. Text and slot delimiters
    // use the original GGUF embedding table without a device round-trip.
    pub fn stage(
        &mut self,
        weights: &LoadedGgufWeights,
        input: &ProbeInputKind,
        window: PrefillKvWindow,
        state_row: usize,
        tokens: &[i32],
        audio: &mut &[f32],
        tap: bool,
    ) -> Result<()> {
        let ProbeInputKind::TokenIds { token_embedding_name, token_embedding_scale: None } = input else {
            return Err(LlamaError::unsupported("expected unscaled Thinker token embeddings"));
        };
        let id = weights.require_tensor_id(token_embedding_name)?;
        let table = weights.ctx.tensor(id).ok_or_else(|| LlamaError::format("missing Thinker embedding table"))?;
        let data = weights.ctx.tensor_data(id).map_err(LlamaError::format)?;
        let width = self.shape.width;
        let batch = tokens.len();
        self.rows.resize(width * batch, 0.0);
        for (&token, row) in tokens.iter().zip(self.rows.chunks_exact_mut(width)) {
            if token == self.shape.marker {
                let (src, rest) = audio.split_at(width);
                row.copy_from_slice(src);
                *audio = rest;
            } else {
                get_rows_ggml_bytes_cpu_into(
                    data, table.desc.ty.ggml_type(), width, table.ne[1] as usize, &[token], row,
                ).ok_or_else(|| LlamaError::format("invalid Thinker token embedding row"))?;
            }
        }

        let layout = &mut self.layout;
        layout.attention_key_base = window.kv_offset;
        layout.attention_key_count = window.bucketed_key_count;
        layout.recurrent_state_rows[0] = i32::try_from(state_row)
            .map_err(|_| LlamaError::format("audio prefill state row exceeds i32"))?;
        layout.output_ids[0] = (batch - 1) as i32;
        // No spatial override. The text position emitter broadcasts these
        // linear positions across every active section of IM-RoPE.
        layout.positions.clear();
        layout.attention_write_indices.clear();
        for pos in window.kv_len - batch..window.kv_len {
            layout.positions.push(pos as i32);
            layout.attention_write_indices.push(i32::try_from(window.kv_offset + pos)
                .map_err(|_| LlamaError::format("audio prefill cache row exceeds i32"))?);
        }
        layout.hidden_write_rows.clear();
        if tap {
            layout.hidden_write_rows.extend(0..batch as i32);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{build_hybrid_decode_graph_with_attention_key_count, build_hybrid_decode_writes,
        validate_hybrid_decode_layout, LogitsProbeInput};
    use crate::session::tests::{inventory_fixture, TempGguf};
    use crate::TensorType::{F16, F32};
    use crate::{GgufFile, GgufKeyValue, GgufString, GgufValue, LlamaArchitecture};
    use makepad_ai_loader::formats::gguf_write::{self, TensorSpec};

    // Give the session's small Qwen35MoE inventory real, distinct weights,
    // a 64-wide rotary head and an identity LM head for checking the tap.
    fn thinker() -> Result<TempGguf> {
        let source = inventory_fixture(LlamaArchitecture::Qwen35Moe)?;
        let file = TempGguf(source.0.with_extension("audio.gguf"));
        let mut gguf = GgufFile::open(&source.0)?;
        for entry in &mut gguf.kv {
            entry.value = match entry.key.as_str() {
                "qwen35moe.attention.head_count" => GgufValue::Uint32(1),
                "qwen35moe.attention.key_length" | "qwen35moe.attention.value_length"
                    | "qwen35moe.rope.dimension_count" => GgufValue::Uint32(64),
                "qwen35moe.rope.dimension_sections" => GgufValue::Array(GgufArray::Int32(vec![11, 11, 10, 0])),
                _ => continue,
            };
        }
        let mut pieces: Vec<_> = (0..64).map(|id| GgufString::new(format!("t{id}").into_bytes())).collect();
        pieces[7] = GgufString::new(AUDIO_PLACEHOLDER.as_bytes().to_vec());
        gguf.kv.push(GgufKeyValue {
            key: "tokenizer.ggml.tokens".into(), value: GgufValue::Array(GgufArray::String(pieces)),
        });
        let tensors: Vec<_> = gguf.tensors.into_iter().map(|t| {
            let dimensions = match t.name.rsplit_once('.').unwrap().0.rsplit('.').next().unwrap() {
                "token_embd" | "output" | "attn_k" | "attn_v" => vec![64, 64],
                "attn_k_norm" | "attn_q_norm" => vec![64],
                _ => t.dimensions,
            };
            TensorSpec { name: t.name, dimensions, tensor_type: F32 }
        }).collect();
        let layout = gguf_write::create(&file.0, &gguf.kv, &tensors)?;
        let mut writer = std::fs::OpenOptions::new().write(true).open(&file.0)?;
        let mut seed = 63u32;
        for (i, tensor) in tensors.iter().enumerate() {
            let mut data = vec![0; layout.tensors[i].size_bytes as usize];
            for (j, bytes) in data.chunks_exact_mut(4).enumerate() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let x = match tensor.name.as_str() {
                    "output.weight" => (j % 65 == 0) as u8 as f32,
                    "output_norm.weight" => 1.5,
                    name if name.ends_with("norm.weight") => 0.5,
                    _ => seed as i32 as f32 * 2e-11,
                };
                bytes.copy_from_slice(&x.to_le_bytes());
            }
            gguf_write::write_range(&mut writer, &layout, i, 0, &data)?;
        }
        Ok(file)
    }

    #[test]
    fn mixed_rows_use_linear_text_positions_and_reuse_staging() -> Result<()> {
        let file = thinker()?;
        let model = LlamaModel::load(&file.0)?;
        let mut spec = model.hybrid_decode_spec(512, 1, F16, F16, F32, F32)?;
        let input = std::mem::replace(&mut spec.input, ProbeInputKind::Embeddings {
            hidden_size: 64, input_type: F32,
        });
        let shape = AudioShape::from_model(&model, 4).unwrap();
        let mut staged = AudioPrefill::new(shape, &spec)?;
        let mut weights = model.execution_plan()?.full_weights.allocate_and_load_with_extra(&model.gguf, 16 << 20)?;
        let window = crate::slots::prefill_kv_window(256, 9, 4, 256, 512, 256)?;
        let ids = [2, 7, 7, 4];
        let rows: Vec<_> = (0..128).map(|i| i as f32).collect();
        assert!(shape.validate(&ids, 64, &rows[..127], None).is_err());
        assert!(shape.validate(&ids, 64, &[f32::NAN; 128], None).is_err());
        assert!(shape.validate(&ids, 64, &rows, Some(&[0.0; 63])).is_err());
        assert!(shape.validate(&[64], 64, &[], None).is_err());
        let allocations = crate::test_alloc::measured(|| {
            let mut audio = &rows[..];
            shape.validate(&ids, 64, &rows, None).unwrap();
            staged.stage(&weights, &input, window, 0, &ids, &mut audio, false).unwrap();
            assert!(audio.is_empty());
        });
        assert_eq!(allocations, 0);
        let table = weights.require_tensor_id("token_embd.weight")?;
        assert_eq!(&staged.rows[..64], weights.ctx.tensor_rows_f32(table, 2..3).unwrap());
        assert_eq!(&staged.rows[64..192], &rows);
        assert_eq!(&staged.rows[192..], weights.ctx.tensor_rows_f32(table, 4..5).unwrap());
        assert_eq!(staged.layout.attention_write_indices, [265, 266, 267, 268]);
        let graph = build_hybrid_decode_graph_with_attention_key_count(
            &mut weights.ctx, &weights.tensor_ids, &spec, None, 4, 1, 256, 256,
        )?;
        validate_hybrid_decode_layout(&weights.ctx, &spec, &graph, &staged.layout)?;
        let writes = build_hybrid_decode_writes(
            &weights.ctx, &spec, &graph, LogitsProbeInput::EmbeddingsF32 { data: &staged.rows, n_tokens: 4 },
            &staged.layout,
        )?;
        let (_, rope) = writes.iter().find(|(id, _)| Some(*id) == graph.input_rope_positions).unwrap();
        let plane: Vec<_> = (9i32..13).flat_map(i32::to_le_bytes).collect();
        assert_eq!(&rope[..3 * plane.len()], plane.repeat(3));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn audio_prefix_restores_exact_logits_and_normalized_hidden_on_metal() -> Result<()> {
        let file = thinker()?;
        let mut session = LlamaSession::load(&file.0, crate::LlamaSessionConfig {
            max_context: Some(256), prefill_batch_size: 3, extra_activation_bytes: 32 << 20,
            ..Default::default()
        })?;
        let ids = [1, 2, 7, 7, 3, 4];
        let audio: Vec<_> = (0..128).map(|i| (i as f32 - 40.0) * 0.01).collect();
        let mut hidden = [0.0; 64];
        let logits = session.prefill_slot_audio_embeddings(0, 0, 0, 0, &ids, &audio, Some(&mut hidden))?;
        assert!(hidden.iter().all(|x| x.is_finite()) && hidden.iter().any(|x| *x != 0.0));
        assert_eq!(logits, hidden);
        let snapshot = session.capture_shared_prefix("audio", 0, ids.len(), 0, ids.to_vec(), ids.len() as i64, true)?;
        assert!(snapshot.recurrent_bytes() > 0 && snapshot.attention_kv_bytes() > 0);
        let next = |session: &mut LlamaSession| -> Result<_> {
            let mut hidden = [0.0; 64];
            let logits = session.prefill_slot_audio_embeddings(0, 0, 0, ids.len(), &[5], &[], Some(&mut hidden))?;
            assert_eq!(logits, hidden);
            Ok(hidden.map(f32::to_bits))
        };
        let expected = next(&mut session)?;
        session.reset()?;
        session.prefill_slot_audio_embeddings(0, 0, 0, 0, &ids, &[0.0; 128], None)?;
        assert_ne!(expected, next(&mut session)?);
        session.restore_shared_prefix_to_slot(&snapshot, 0, 0, 0)?;
        assert_eq!(expected, next(&mut session)?);
        Ok(())
    }
}
