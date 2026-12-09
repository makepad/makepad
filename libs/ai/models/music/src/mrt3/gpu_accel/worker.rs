#![forbid(unsafe_code)]

use super::arena::{Inputs, Layout};
use super::codec::{CodecGpu, CodecPlan};
use super::graph::{family, logits_index, warm_index};
use super::{build_rope_matrix, pack_f32, pack_i32, Frame, Sampled};
use crate::backend::{DeviceGraphSession, DeviceRuntime};
use crate::mrt3::depthformer::prev_level_input;
use crate::mrt3::{ops, Mrt3Config, MRT3_OUTPUT_CODEC_CHANNELS as LEVELS};
use crate::yue2_graph::read_output;
use crate::{DiffusionError, Result};
use makepad_ai_llm::{Context, TensorId};
use std::sync::{
    mpsc::{Receiver, Sender},
    Arc, Once,
};

pub(super) struct Worker {
    // Drop the sessions on their creating thread, before their context.
    sessions: Vec<DeviceGraphSession>,
    ctx: Context,
    codec: Option<CodecGpu>,
    cfg: Mrt3Config,
    outputs: Vec<Option<TensorId>>,
    target_embedding: Arc<[f32]>,
    inputs: [Inputs; 2],
    rope: TensorId,
    valid: TensorId,
    dad: TensorId,
}

impl Worker {
    pub fn new(
        cfg: Mrt3Config,
        layout: Layout,
        probe: Sender<Option<bool>>,
        codec_plan: Receiver<CodecPlan>,
        upload: Receiver<Vec<u8>>,
        target_embedding: Arc<[f32]>,
    ) -> Result<Option<Self>> {
        let runtime = match DeviceRuntime::new() {
            Ok(rt) => rt,
            Err(e) if std::env::var_os("MAKEPAD_AI_GRAPH_BACKEND").is_none() => {
                static NO_DEVICE: Once = Once::new();
                NO_DEVICE.call_once(|| eprintln!("MRT3: compiled GPU unavailable, using the existing execution path: {e}"));
                let _ = probe.send(None);
                return Ok(None);
            }
            Err(err) => {
                let _ = probe.send(None);
                return Err(err);
            }
        };
        if let Some(reason) = layout.incompatibility(&runtime) {
            static METAL_PRECISION: Once = Once::new();
            static CUDA_ALIGNMENT: Once = Once::new();
            let notice = match runtime {
                DeviceRuntime::Metal(_) => &METAL_PRECISION,
                DeviceRuntime::Cuda(_) => &CUDA_ALIGNMENT,
            };
            notice.call_once(|| eprintln!("MRT3: {reason}, using the existing execution path"));
            let _ = probe.send(None);
            return Ok(None);
        }
        let want_codec = CodecGpu::supports(&runtime);
        let _ = probe.send(Some(want_codec));
        let mut ctx = layout.context(runtime.device())?;
        let programs = family(&mut ctx, &cfg, &layout).map_err(DiffusionError::model)?;
        let family: Vec<_> = programs.iter().map(|p| (&p.graph, p.output.as_slice())).collect();
        let sessions = layout.compile(&runtime, &mut ctx, &family, &upload)?;
        let codec = if want_codec {
            let plan = codec_plan
                .recv()
                .map_err(|_| DiffusionError::model("MRT3 codec plan channel disconnected"))?;
            Some(CodecGpu::compile(&runtime, &cfg, plan, &upload)?)
        } else {
            None
        };
        let outputs = programs.iter().map(|p| p.output).collect();
        Ok(Some(Self {
            sessions,
            ctx,
            codec,
            outputs,
            cfg,
            target_embedding,
            inputs: layout.inputs,
            rope: layout.rope,
            valid: layout.valid,
            dad: layout.dad,
        }))
    }

    pub fn has_codec(&self) -> bool {
        self.codec.is_some()
    }

    pub fn mark_codec_dirty(&mut self, slot: usize) {
        if let Some(codec) = self.codec.as_mut() {
            codec.mark_dirty(slot);
        }
    }

    pub fn encode_latent(&mut self, slot: usize, spec: &[f32]) -> Result<Vec<f32>> {
        self.codec
            .as_mut()
            .ok_or_else(|| DiffusionError::model("MRT3 GPU codec unavailable"))?
            .encode_latent(slot, spec)
    }

    pub fn decode_spec(&mut self, slot: usize, latent: &[f32]) -> Result<Vec<f32>> {
        self.codec
            .as_mut()
            .ok_or_else(|| DiffusionError::model("MRT3 GPU codec unavailable"))?
            .decode_spec(slot, latent)
    }

    pub fn reset_codec(&mut self, slot: usize, enc: bool, dec: bool) -> Result<()> {
        if let Some(codec) = self.codec.as_mut() {
            codec.reset(slot, enc, dec)?;
        }
        Ok(())
    }

    fn logits(&self, graph: usize, writes: &[(TensorId, &[u8])], batches: usize) -> Result<Vec<f32>> {
        let id = self.outputs[graph].ok_or_else(|| DiffusionError::model("MRT3 graph has no logits"))?;
        let run = self.sessions[graph].execute(&self.ctx, writes, &[id])?;
        let bytes = run.outputs.get(&id).ok_or_else(|| DiffusionError::model("MRT3 graph returned no logits"))?;
        if bytes.len() != 4 * batches * self.cfg.codec_codebook {
            return Err(DiffusionError::model("MRT3 graph returned the wrong logits shape"));
        }
        Ok(read_output(bytes))
    }

    pub fn run(&self, f: Frame) -> Result<Sampled> {
        let c = &self.cfg;
        let batches = 1 + usize::from(f.mirror.enabled);
        let io = self.inputs[batches - 1];
        if f.warm {
            self.sessions[warm_index(f.slot)].execute(&self.ctx, &[], &[])?;
        }
        let cap = c.max_past_horizon + 1;
        let stride = cap + 1;
        let mut valid = vec![f32::NEG_INFINITY; stride];
        let mut dad = vec![0.0; stride];
        valid[cap] = 0.0;
        dad[cap] = 1.0;
        for pos in f.position.saturating_sub(c.max_past_horizon)..=f.position {
            valid[pos % cap] = 0.0;
            dad[pos % cap] = ops::dad_keep_prob(f.position - pos, f.dad_alpha, c.dad_rate);
        }
        let rows: Vec<_> = (0..batches * c.num_heads).map(|h| (h * stride + f.position % cap) as i32).collect();
        let writes = [
            (io.mulan, pack_f32(&f.mulan)),
            (io.regular, pack_f32(&f.regular)),
            (io.temporal, pack_f32(&f.temporal)),
            (self.rope, pack_f32(&build_rope_matrix(c.d_head, f.position, c.rope_max_wavelength))),
            (self.valid, pack_f32(&valid)),
            (self.dad, pack_f32(&dad)),
            (io.rows, pack_i32(&rows)),
        ];
        let writes = writes.each_ref().map(|(id, data)| (*id, data.as_slice()));
        let mut sampled = Sampled { tokens: [0; LEVELS], rng: f.rng, trace: Vec::new() };
        for level in 0..LEVELS {
            let graph = logits_index(f.slot, level, batches);
            let mut logits = if level == 0 {
                self.logits(graph, &writes, batches)?
            } else {
                let row = prev_level_input(c, &self.target_embedding, level - 1, sampled.tokens[level - 1]);
                self.logits(graph, &[(io.prev, &pack_f32(&row.repeat(batches)))], batches)?
            };
            for row in logits.chunks_exact_mut(c.codec_codebook) {
                ops::soft_cap_inplace(row, c.logit_soft_cap);
                ops::log_softmax_inplace(row);
            }
            let guided = if f.mirror.enabled {
                let (prompt, reference) = logits.split_at(c.codec_codebook);
                ops::mirror_guidance(prompt, reference, ops::mirror_weight(&f.mirror, level))
            } else {
                logits
            };
            sampled.tokens[level] = ops::sample_token(&guided, f.temperature, f.top_k, &mut sampled.rng) as u16;
            if f.trace {
                sampled.trace.push(guided);
            }
        }
        Ok(sampled)
    }
}
