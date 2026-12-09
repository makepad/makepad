//! Depthformer: branched 24-channel conditioning -> Encoder (`XXL_SHALLOW_10`) -> Temporal
//! Decoder (`XXL_SHALLOW_10`, DAD self-attention + streaming cross-attention) -> Depth Decoder
//! (`L_SHALLOW_TPU_OPTIMIZED_6`, 12 RVQ levels per frame). Every block is `primer_hybrid`:
//! `x = x + RMSNorm(F(RMSNorm(x, pre)), post)`. Mirror runs a second batch row with the style
//! masked and blends the two log-probabilities per RVQ level.

use super::ops::{self, DadParams, RingView};
use super::weights::{Mrt3LinearWeight, Mrt3Weights};
use super::{Mrt3Config, Mrt3Control, Mrt3ExecMode, MRT3_INPUT_CODEC_CHANNELS, MRT3_MULAN_CHANNELS, MRT3_NUM_RESERVED_TOKENS, MRT3_OUTPUT_CODEC_CHANNELS};
use crate::Result;
use std::sync::Arc;

pub struct AttnWeights {
    pub pre_norm: Vec<f32>,
    pub post_norm: Vec<f32>,
    pub q: Mrt3LinearWeight,
    pub k: Mrt3LinearWeight,
    pub v: Mrt3LinearWeight,
    pub o: Mrt3LinearWeight,
    /// Per-head sink logits (encoder and temporal decoder only).
    pub sink: Option<Vec<f32>>,
}

pub struct FfnWeights {
    pub pre_norm: Vec<f32>,
    pub post_norm: Vec<f32>,
    pub w1: Mrt3LinearWeight,
    pub w2: Mrt3LinearWeight,
}

pub struct EncoderLayerWeights {
    pub self_attn: AttnWeights,
    pub ffn: FfnWeights,
}

pub struct TemporalLayerWeights {
    pub self_attn: AttnWeights,
    pub cross_attn: AttnWeights,
    pub ffn: FfnWeights,
}

pub struct DepthLayerWeights {
    pub self_attn: AttnWeights,
    pub ffn: FfnWeights,
}

pub struct DepthformerWeights {
    /// `[d_model, mulan_embed_dim]`, no bias.
    pub mulan_adapter: Mrt3LinearWeight,
    /// `[rows >= regular_vocab_unpadded, d_model]`.
    pub regular_embedding: Vec<f32>,
    pub encoder_layers: Vec<EncoderLayerWeights>,
    pub encoder_ln_scale: Vec<f32>,
    pub encoder_ln_bias: Vec<f32>,
    /// `[rows >= target_vocab_size, d_model]`.
    pub target_embedding: Arc<[f32]>,
    pub temporal_layers: Vec<TemporalLayerWeights>,
    /// `[depth_d_model, d_model]`, no bias.
    pub depth_input_adapter: Mrt3LinearWeight,
    pub depth_layers: Vec<DepthLayerWeights>,
    pub final_ln_scale: Vec<f32>,
    pub final_ln_bias: Vec<f32>,
    /// `to_logits` rows `[6 + q*cb .. 6 + (q+1)*cb]` for each RVQ level `q`.
    pub to_logits_slices: [Mrt3LinearWeight; MRT3_OUTPUT_CODEC_CHANNELS],
}

pub struct KvRingCache {
    pub k: Vec<f32>, // [2 * cap * num_heads * d_head] (allocated for max_batch=2 to support zero-alloc Mirror toggle)
    pub v: Vec<f32>,
    pub capacity: usize,
    pub num_heads: usize,
    pub d_head: usize,
    pub written_total: usize,
}

impl KvRingCache {
    pub fn new(capacity: usize, num_heads: usize, d_head: usize) -> Self {
        let n = 2 * capacity * num_heads * d_head;
        Self { k: vec![0.0; n], v: vec![0.0; n], capacity, num_heads, d_head, written_total: 0 }
    }

    fn batch_len(&self) -> usize {
        self.capacity * self.num_heads * self.d_head
    }

    pub fn view(&self, batch: usize) -> RingView<'_> {
        let r = batch * self.batch_len()..(batch + 1) * self.batch_len();
        RingView { k: &self.k[r.clone()], v: &self.v[r], capacity: self.capacity, num_heads: self.num_heads, d_head: self.d_head }
    }

    pub fn write(&mut self, batch: usize, pos: usize, k: &[f32], v: &[f32]) {
        let stride = self.num_heads * self.d_head;
        let o = batch * self.batch_len() + (pos % self.capacity) * stride;
        self.k[o..o + stride].copy_from_slice(k);
        self.v[o..o + stride].copy_from_slice(v);
        if batch == 0 {
            self.written_total = self.written_total.max(pos + 1);
        }
    }

    /// Mirror switched on mid-session: batch 1 starts from batch 0's past context.
    pub fn warm_copy_batch0_to_1(&mut self) {
        let n = self.batch_len();
        self.k.copy_within(0..n, n);
        self.v.copy_within(0..n, n);
    }

    fn clear(&mut self) {
        self.k.fill(0.0);
        self.v.fill(0.0);
        self.written_total = 0;
    }
}

pub struct DepthformerState {
    pub enc_kv: Vec<KvRingCache>,        // enc_layers,  cap = max_past_horizon + 1
    pub temp_self_kv: Vec<KvRingCache>,  // temp_layers, cap = max_past_horizon + 1
    pub temp_cross_kv: Vec<KvRingCache>, // temp_layers, cap = max_past_horizon + 1
    pub depth_kv: Vec<KvRingCache>,      // depth_layers, cap = 12 (reset every frame)
    pub prev_output_tokens: Option<[u16; MRT3_OUTPUT_CODEC_CHANNELS]>,
    pub mirror_was_active: bool, // triggers warm KV copy batch 0 -> batch 1 on false->true transition
    pub step_index: u64,
    pub rng_state: u64,
}

impl DepthformerState {
    pub fn new(cfg: &Mrt3Config, seed: u64) -> Self {
        let cap = cfg.max_past_horizon + 1;
        let main = |n: usize| (0..n).map(|_| KvRingCache::new(cap, cfg.num_heads, cfg.d_head)).collect::<Vec<_>>();
        Self {
            enc_kv: main(cfg.enc_layers),
            temp_self_kv: main(cfg.temp_layers),
            temp_cross_kv: main(cfg.temp_layers),
            depth_kv: (0..cfg.depth_layers)
                .map(|_| KvRingCache::new(MRT3_OUTPUT_CODEC_CHANNELS, cfg.depth_num_heads, cfg.depth_d_head))
                .collect(),
            ..Self::new_device_resident(seed)
        }
    }

    /// The compiled graphs own both batches of KV. Reset only restarts the validity window.
    pub fn new_device_resident(seed: u64) -> Self {
        Self {
            enc_kv: Vec::new(),
            temp_self_kv: Vec::new(),
            temp_cross_kv: Vec::new(),
            depth_kv: Vec::new(),
            prev_output_tokens: None,
            mirror_was_active: false,
            step_index: 0,
            rng_state: seed,
        }
    }

    pub fn reset(&mut self, seed: u64) {
        for c in self.enc_kv.iter_mut().chain(&mut self.temp_self_kv).chain(&mut self.temp_cross_kv).chain(&mut self.depth_kv) {
            c.clear();
        }
        self.prev_output_tokens = None;
        self.mirror_was_active = false;
        self.step_index = 0;
        self.rng_state = seed;
    }
}

/// `cfg_musiccoca` bin (`[-1.0, 4.0]` step 0.2, IEEE round-half-to-even like NumPy) + 6 reserved.
pub fn cfg_bin_musiccoca(v: f32) -> usize {
    ((v.clamp(-1.0, 4.0) + 1.0) / 0.2).round_ties_even().clamp(0.0, 25.0) as usize + 6
}

/// `cfg_audio` bin (`[0.0, 2.0]` step 0.1) + 6 reserved.
pub fn cfg_bin_audio(v: f32) -> usize {
    (v.clamp(0.0, 2.0) / 0.1).round_ties_even().clamp(0.0, 20.0) as usize + 6
}

/// `cfg_role` bin (`[-1.0, 4.0]` step 0.2) + 6 reserved.
pub fn cfg_bin_role(v: f32) -> usize {
    cfg_bin_musiccoca(v)
}

/// `-1 -> 6` (dropout), `t -> t + 7` (clamped to the codebook).
fn local_token(raw: i32, codebook: usize) -> usize {
    if raw < 0 {
        super::MRT3_DROPOUT_TOKEN
    } else {
        (raw as usize).min(codebook - 1) + 7
    }
}

/// Regular-embedder rows of the 12 channels: 8 input codec tokens, role, 3 CFG bins.
pub fn regular_rows(cfg: &Mrt3Config, input_tokens: &[i32; MRT3_INPUT_CODEC_CHANNELS], control: &Mrt3Control) -> [usize; 12] {
    let off = cfg.regular_channel_offsets();
    let mut rows = [0usize; 12];
    for c in 0..MRT3_INPUT_CODEC_CHANNELS {
        rows[c] = off[c] + local_token(input_tokens[c], cfg.codec_codebook);
    }
    rows[8] = off[8] + local_token(control.role.raw_token(), cfg.role_codebook);
    rows[9] = off[9] + cfg_bin_musiccoca(control.cfg_musiccoca);
    rows[10] = off[10] + cfg_bin_audio(control.cfg_audio);
    rows[11] = off[11] + cfg_bin_role(control.cfg_role);
    rows
}

/// MuLan table rows of the 12 style channels (`i * (7 + mulan_cb) + local token`).
pub fn mulan_rows(cfg: &Mrt3Config, style: &[i32; MRT3_MULAN_CHANNELS]) -> [usize; 12] {
    std::array::from_fn(|i| i * (7 + cfg.mulan_codebook) + local_token(style[i], cfg.mulan_codebook))
}

#[derive(Clone, Copy)]
struct Geom {
    heads: usize,
    d_head: usize,
    eps: f32,
    theta: f32,
}

struct Ctx<'a> {
    w: &'a Mrt3Weights,
    exec: Mrt3ExecMode,
}

impl Ctx<'_> {
    fn linear(&self, x: &[f32], lw: &Mrt3LinearWeight) -> Result<Vec<f32>> {
        ops::linear_nt(x, 1, lw, &self.w.owner, self.exec)
    }
}

fn row_slice(table: &[f32], index: usize, width: usize) -> &[f32] {
    &table[index * width..(index + 1) * width]
}

fn add_into(dst: &mut [f32], src: &[f32]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d += s;
    }
}

/// `x += RMSNorm(O(attn(RoPE(Q h), RoPE(K m), V m)), post)` with `h = RMSNorm(x, pre)` and
/// `m = memory.unwrap_or(h)`; the new key/value lands in ring slot `pos % cap`.
#[allow(clippy::too_many_arguments)]
fn attn_block(ctx: &Ctx, aw: &AttnWeights, g: Geom, x: &mut [f32], kv: &mut KvRingCache, batch: usize, pos: usize, start: usize, memory: Option<&[f32]>, dad: Option<DadParams>) -> Result<()> {
    let mut h = x.to_vec();
    ops::rms_norm(&mut h, &aw.pre_norm, g.eps);
    let mut q = ctx.linear(&h, &aw.q)?;
    let src = memory.unwrap_or(&h);
    let mut k = ctx.linear(src, &aw.k)?;
    let v = ctx.linear(src, &aw.v)?;
    ops::rope_half_split(&mut q, g.heads, g.d_head, pos, g.theta);
    ops::rope_half_split(&mut k, g.heads, g.d_head, pos, g.theta);
    kv.write(batch, pos, &k, &v);
    let mut att = vec![0.0f32; g.heads * g.d_head];
    ops::ring_attention(&q, kv.view(batch), pos, start, aw.sink.as_deref(), dad, &mut att);
    let mut o = ctx.linear(&att, &aw.o)?;
    ops::rms_norm(&mut o, &aw.post_norm, g.eps);
    add_into(x, &o);
    Ok(())
}

/// `x += RMSNorm(W2 gelu(W1 RMSNorm(x, pre) + b1) + b2, post)`.
fn ffn_block(ctx: &Ctx, fw: &FfnWeights, eps: f32, x: &mut [f32]) -> Result<()> {
    let mut h = x.to_vec();
    ops::rms_norm(&mut h, &fw.pre_norm, eps);
    let mut a = ctx.linear(&h, &fw.w1)?;
    a.iter_mut().for_each(|v| *v = ops::gelu_approx(*v));
    let mut o = ctx.linear(&a, &fw.w2)?;
    ops::rms_norm(&mut o, &fw.post_norm, eps);
    add_into(x, &o);
    Ok(())
}

/// `x_enc = 0.5 * (Dense(Σ E_mulan[rows]) + (1/12) Σ E_reg[rows])` (`Parallel(MEAN)`).
fn embed_conditioning(ctx: &Ctx, reg: &[usize; 12], style: &[i32; MRT3_MULAN_CHANNELS]) -> Result<Vec<f32>> {
    let (h, b1) = embed_conditioning_parts(ctx.w, reg, style);
    let mut x = ctx.linear(&h, &ctx.w.depthformer.mulan_adapter)?;
    for (v, b) in x.iter_mut().zip(&b1) {
        *v = 0.5 * (*v + b / 12.0);
    }
    Ok(x)
}

pub(crate) fn embed_conditioning_parts(w: &Mrt3Weights, reg: &[usize; 12], style: &[i32; 12]) -> (Vec<f32>, Vec<f32>) {
    let cfg = &w.config;
    let dfw = &w.depthformer;
    let mut h = vec![0.0f32; cfg.mulan_embed_dim];
    for r in mulan_rows(cfg, style) {
        add_into(&mut h, row_slice(&w.mulan_embedding, r, cfg.mulan_embed_dim));
    }
    let mut b1 = vec![0.0f32; cfg.d_model];
    for &r in reg {
        add_into(&mut b1, row_slice(&dfw.regular_embedding, r, cfg.d_model));
    }
    (h, b1)
}

/// `(sqrt(d_model) / 12) * Σ_q E_target[prev_ids[q]]`, `prev_ids = [0; 12]` before the first frame.
pub(crate) fn temporal_input(w: &Mrt3Weights, prev: Option<[u16; MRT3_OUTPUT_CODEC_CHANNELS]>) -> Vec<f32> {
    let cfg = &w.config;
    let cb = cfg.codec_codebook;
    let mut x = vec![0.0f32; cfg.d_model];
    for q in 0..MRT3_OUTPUT_CODEC_CHANNELS {
        let row = prev.map_or(0, |p| MRT3_NUM_RESERVED_TOKENS + q * cb + (p[q] as usize).min(cb - 1));
        add_into(&mut x, row_slice(&w.depthformer.target_embedding, row, cfg.d_model));
    }
    let s = (cfg.d_model as f32).sqrt() / 12.0;
    x.iter_mut().for_each(|v| *v *= s);
    x
}

pub(crate) fn prev_level_input(cfg: &Mrt3Config, table: &[f32], previous_level: usize, token: u16) -> Vec<f32> {
    let index = MRT3_NUM_RESERVED_TOKENS + previous_level * cfg.codec_codebook + usize::from(token);
    let scale = (cfg.d_model as f32).sqrt();
    row_slice(table, index, cfg.d_model).iter().map(|v| v * scale).collect()
}

pub fn depthformer_step(
    weights: &Mrt3Weights,
    state: &mut DepthformerState,
    input_tokens: &[i32; MRT3_INPUT_CODEC_CHANNELS],
    style_tokens: &[i32; MRT3_MULAN_CHANNELS],
    control: &Mrt3Control,
    silent_tokens: &[u16; MRT3_OUTPUT_CODEC_CHANNELS],
    exec: Mrt3ExecMode,
) -> Result<[u16; MRT3_OUTPUT_CODEC_CHANNELS]> {
    depthformer_step_traced(weights, state, input_tokens, style_tokens, control, silent_tokens, exec, None)
}

/// [`depthformer_step`] that also records the guided log-probabilities of each RVQ level.
#[allow(clippy::too_many_arguments)]
pub fn depthformer_step_traced(
    weights: &Mrt3Weights,
    state: &mut DepthformerState,
    input_tokens: &[i32; MRT3_INPUT_CODEC_CHANNELS],
    style_tokens: &[i32; MRT3_MULAN_CHANNELS],
    control: &Mrt3Control,
    silent_tokens: &[u16; MRT3_OUTPUT_CODEC_CHANNELS],
    exec: Mrt3ExecMode,
    mut trace: Option<&mut Vec<Vec<f32>>>,
) -> Result<[u16; MRT3_OUTPUT_CODEC_CHANNELS]> {
    let cfg = &weights.config;
    let dfw = &weights.depthformer;
    let ctx = Ctx { w: weights, exec };
    let t = state.step_index as usize;
    let mirror = control.mirror.enabled;
    if mirror && !state.mirror_was_active {
        for c in state.enc_kv.iter_mut().chain(&mut state.temp_self_kv).chain(&mut state.temp_cross_kv) {
            c.warm_copy_batch0_to_1();
        }
    }
    state.mirror_was_active = mirror;
    let batches = if mirror { 2 } else { 1 };
    let main = Geom { heads: cfg.num_heads, d_head: cfg.d_head, eps: cfg.norm_eps, theta: cfg.rope_max_wavelength };
    let depth = Geom { heads: cfg.depth_num_heads, d_head: cfg.depth_d_head, ..main };
    let reg = regular_rows(cfg, input_tokens, control);
    let start = t.saturating_sub(cfg.max_past_horizon);
    let dad = DadParams { alpha: control.dad_alpha.clamp(0.0, 1.0), rate: cfg.dad_rate };
    let x_temp = temporal_input(weights, state.prev_output_tokens);

    let mut temporal_out = Vec::with_capacity(batches);
    for b in 0..batches {
        // Batch 1 (Mirror live reference): masked style, same audio, role and CFG.
        let style = if b == 0 { *style_tokens } else { [-1; MRT3_MULAN_CHANNELS] };
        let mut x = embed_conditioning(&ctx, &reg, &style)?;
        for (l, lw) in dfw.encoder_layers.iter().enumerate() {
            attn_block(&ctx, &lw.self_attn, main, &mut x, &mut state.enc_kv[l], b, t, start, None, None)?;
            ffn_block(&ctx, &lw.ffn, cfg.norm_eps, &mut x)?;
        }
        ops::fp32_layer_norm(&mut x, &dfw.encoder_ln_scale, &dfw.encoder_ln_bias, cfg.norm_eps);
        let mut h = x_temp.clone();
        for (l, lw) in dfw.temporal_layers.iter().enumerate() {
            attn_block(&ctx, &lw.self_attn, main, &mut h, &mut state.temp_self_kv[l], b, t, start, None, Some(dad))?;
            attn_block(&ctx, &lw.cross_attn, main, &mut h, &mut state.temp_cross_kv[l], b, t, start, Some(&x), None)?;
            ffn_block(&ctx, &lw.ffn, cfg.norm_eps, &mut h)?;
        }
        temporal_out.push(h);
    }

    for c in &mut state.depth_kv {
        c.written_total = 0;
    }
    let mut sampled = [0u16; MRT3_OUTPUT_CODEC_CHANNELS];
    for q in 0..MRT3_OUTPUT_CODEC_CHANNELS {
        let prev_level = (q > 0).then(|| prev_level_input(cfg, &dfw.target_embedding, q - 1, sampled[q - 1]));
        let mut lps: Vec<Vec<f32>> = Vec::with_capacity(batches);
        for (b, temporal) in temporal_out.iter().enumerate() {
            let mut x = ctx.linear(prev_level.as_deref().unwrap_or(temporal), &dfw.depth_input_adapter)?;
            for (l, lw) in dfw.depth_layers.iter().enumerate() {
                attn_block(&ctx, &lw.self_attn, depth, &mut x, &mut state.depth_kv[l], b, q, 0, None, None)?;
                ffn_block(&ctx, &lw.ffn, cfg.norm_eps, &mut x)?;
            }
            ops::fp32_layer_norm(&mut x, &dfw.final_ln_scale, &dfw.final_ln_bias, cfg.norm_eps);
            let mut logits = ctx.linear(&x, &dfw.to_logits_slices[q])?;
            ops::soft_cap_inplace(&mut logits, cfg.logit_soft_cap);
            ops::log_softmax_inplace(&mut logits);
            lps.push(logits);
        }
        let guided = if batches == 2 {
            ops::mirror_guidance(&lps[0], &lps[1], ops::mirror_weight(&control.mirror, q))
        } else {
            lps.swap_remove(0)
        };
        sampled[q] = ops::sample_token(&guided, control.temperature, control.top_k, &mut state.rng_state) as u16;
        if let Some(tr) = trace.as_deref_mut() {
            tr.push(guided);
        }
    }
    if control.forced_silence {
        sampled = *silent_tokens;
    }
    state.prev_output_tokens = Some(sampled);
    state.step_index += 1;
    Ok(sampled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mrt3::ops::{dad_keep_prob, linear_nt_cpu, mirror_guidance, mirror_weight, ring_attention, splitmix64, unit_open_from_bits};
    use crate::mrt3::{Mrt3MirrorConfig, Mrt3Role, Mrt3WeightPrecision, StyleInput};

    const STYLE: [i32; 12] = [3, -1, 7, 0, 31, 5, -1, 12, 9, 1, 2, 30];
    const SILENT: [u16; 12] = [4, 8, 15, 16, 23, 31, 0, 1, 2, 3, 5, 6];

    fn input_for(t: usize) -> [i32; 8] {
        if t == 0 {
            [-1; 8]
        } else {
            std::array::from_fn(|c| ((t * 5 + c * 3) % 32) as i32)
        }
    }

    fn run(w: &Mrt3Weights, st: &mut DepthformerState, ctrl: &Mrt3Control, frames: usize, trace: &mut Vec<Vec<f32>>) -> Vec<[u16; 12]> {
        (0..frames)
            .map(|_| {
                let t = st.step_index as usize;
                depthformer_step_traced(w, st, &input_for(t), &STYLE, ctrl, &SILENT, Mrt3ExecMode::CpuOnly, Some(&mut *trace)).unwrap()
            })
            .collect()
    }

    fn max_diff(a: &[Vec<f32>], b: &[Vec<f32>]) -> f32 {
        a.iter().flatten().zip(b.iter().flatten()).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max)
    }

    #[test]
    fn depthformer_invariants_kv_ring_dad_softcap_mirror_and_q8() {
        let cfg = Mrt3Config::tiny_test();
        let (w, raw, _) = Mrt3Weights::synthetic_with_tensors(&cfg, Mrt3WeightPrecision::F32, 21).unwrap();
        let ctrl = Mrt3Control { style: StyleInput::Tokens(STYLE), ..Mrt3Control::default() };
        let greedy = Mrt3Control { temperature: 0.0, ..ctrl.clone() };

        // 1. KV ring wrap-around past the 9-slot ring; soft-capped log-probs stay finite.
        let mut st = DepthformerState::new(&cfg, 1);
        let mut tr = Vec::new();
        let toks = run(&w, &mut st, &ctrl, cfg.max_past_horizon + 6, &mut tr);
        assert!(toks.iter().flatten().all(|&t| (t as usize) < cfg.codec_codebook), "tokens in range");
        assert!(tr.iter().flatten().all(|v| v.is_finite() && *v <= 0.0), "finite log-probabilities");
        assert_eq!((st.enc_kv[0].written_total, st.step_index), (cfg.max_past_horizon + 6, 14), "ring wrapped");

        // 2. DAD keep probabilities, sink-before-DAD attention, temporal-self-attention only.
        assert_eq!(dad_keep_prob(0, 0.9, 0.999), 1.0, "keep_prob(0) == 1");
        for d in 1..=cfg.max_past_horizon.max(50) {
            assert!(dad_keep_prob(d, 0.9, 0.999) < dad_keep_prob(d - 1, 0.9, 0.999), "strictly decreasing at {d}");
            assert_eq!(dad_keep_prob(d, 1.0, 0.999), 1.0, "alpha 1 keeps everything at {d}");
        }
        let (k, v) = (vec![1.0f32, 0.0, 0.5, 0.5], vec![2.0f32, 4.0, -1.0, 3.0]);
        let mut out = [0.0f32; 2];
        let ring = RingView { k: &k, v: &v, capacity: 2, num_heads: 1, d_head: 2 };
        ring_attention(&[1.0, 0.0], ring, 3, 2, Some(&[0.3]), Some(DadParams { alpha: 0.9, rate: 0.999 }), &mut out);
        let s = 1.0 / 2f32.sqrt();
        // slot 0 = position 2 (score s, distance 1), slot 1 = position 3 (score s/2, distance 0)
        let (e_sink, e_pos2, e_pos3) = (0.3f32.exp(), s.exp(), (0.5 * s).exp());
        let denom = e_sink + e_pos2 + e_pos3;
        let p2 = e_pos2 / denom * dad_keep_prob(1, 0.9, 0.999);
        let p3 = e_pos3 / denom;
        let expect = [p2 * 2.0 + p3 * -1.0, p2 * 4.0 + p3 * 3.0];
        assert!((out[0] - expect[0]).abs() < 1e-6 && (out[1] - expect[1]).abs() < 1e-6, "sink in denominator, DAD unrenormalized: {out:?} vs {expect:?}");
        let (mut a, mut b) = (DepthformerState::new(&cfg, 5), DepthformerState::new(&cfg, 5));
        let (mut ta, mut tb) = (Vec::new(), Vec::new());
        run(&w, &mut a, &greedy, 4, &mut ta);
        run(&w, &mut b, &Mrt3Control { dad_alpha: 0.2, ..greedy.clone() }, 4, &mut tb);
        assert!(a.enc_kv[0].k == b.enc_kv[0].k && a.enc_kv[0].v == b.enc_kv[0].v, "DAD never touches the encoder");
        assert!(a.temp_cross_kv[0].k == b.temp_cross_kv[0].k, "DAD never touches cross-attention");
        assert_eq!(max_diff(&ta[..12], &tb[..12]), 0.0, "one position: DAD keeps it whole");
        assert!(max_diff(&ta[12..], &tb[12..]) > 1e-4, "DAD changes temporal self-attention");

        // 3. Determinism, greedy, top_k = 0, open-interval Gumbel uniforms.
        let seeded = |seed: u64, c: &Mrt3Control| run(&w, &mut DepthformerState::new(&cfg, seed), c, 4, &mut Vec::new());
        assert_eq!(seeded(7, &ctrl), seeded(7, &ctrl), "same seed -> identical tokens");
        assert_eq!(seeded(7, &greedy), seeded(99, &greedy), "temperature 0 ignores the seed");
        let full = |k: usize| Mrt3Control { top_k: k, ..ctrl.clone() };
        assert_eq!(seeded(3, &full(0)), seeded(3, &full(cfg.codec_codebook)), "top_k 0 == full vocabulary");
        assert!(unit_open_from_bits(0) > 0.0 && unit_open_from_bits(u64::MAX) < 1.0, "extremes stay open");
        let mut rng = 17u64;
        assert!((0..4096).all(|_| {
            let u = unit_open_from_bits(splitmix64(&mut rng));
            u > 0.0 && u < 1.0
        }));

        // 4. CFG bins round half to even on exact half steps (f32::round would go up).
        for (v, q, bin) in [(0.05f32, 0.5f32, 6), (0.25, 2.5, 8), (0.35, 3.5, 10)] {
            assert_eq!(v / 0.1, q, "exact half step for cfg_audio {v}");
            assert_eq!(cfg_bin_audio(v), bin, "cfg_audio {v}");
        }
        for (v, q, bin) in [(-0.5f32, 2.5f32, 8), (0.5, 7.5, 14)] {
            assert_eq!((v + 1.0) / 0.2, q, "exact half step for cfg {v}");
            assert_eq!((cfg_bin_musiccoca(v), cfg_bin_role(v)), (bin, bin), "cfg_musiccoca/role {v}");
        }
        assert_eq!((cfg_bin_musiccoca(10.0), cfg_bin_audio(-1.0)), (31, 6), "clamped bins");
        let base = Mrt3Config::base();
        let rows = regular_rows(&base, &[-1, 5, 0, 0, 0, 0, 0, 1023], &Mrt3Control::default());
        assert_eq!(rows, [6, 1031 + 12, 2062 + 7, 3093 + 7, 4124 + 7, 5155 + 7, 6186 + 7, 7217 + 1030, 8261, 8278, 8310, 8337], "base regular rows");
        let masked = Mrt3Control { role: Mrt3Role::Masked, ..Mrt3Control::default() };
        assert_eq!(regular_rows(&base, &[0; 8], &masked)[8], 8248 + 6, "masked role -> dropout");

        // 5. Pre-sliced to_logits == full projection sliced to [6 + q*cb .. 6 + (q+1)*cb].
        let find = |n: &str| raw.iter().find(|t| t.name == n).unwrap();
        let (kern, bias) = (find("params/depthformer/decoder/depth_body/to_logits/kernel"), find("params/depthformer/decoder/depth_body/to_logits/bias"));
        let (dd, vocab) = (cfg.depth_d_model, kern.shape[1]);
        let mut hrng = 31u64;
        let h: Vec<f32> = (0..dd).map(|_| (splitmix64(&mut hrng) >> 40) as f32 / (1u64 << 23) as f32 - 1.0).collect();
        let fullp: Vec<f32> = (0..vocab).map(|j| bias.data[j] + (0..dd).map(|i| h[i] * kern.data[i * vocab + j]).sum::<f32>()).collect();
        for q in 0..12 {
            let got = linear_nt_cpu(&h, 1, &w.depthformer.to_logits_slices[q]);
            let off = 6 + q * cfg.codec_codebook;
            let err = got.iter().zip(&fullp[off..off + cfg.codec_codebook]).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(err < 1e-5, "to_logits slice {q} err {err}");
        }

        // 6. Mirror: w = 0 reproduces batch 1; gate interpolation; direction; warm KV copy.
        let mirror0 = Mrt3Control { mirror: Mrt3MirrorConfig { enabled: true, ..Mrt3MirrorConfig::default() }, ..ctrl.clone() };
        let (mut t1, mut t2) = (Vec::new(), Vec::new());
        let single = run(&w, &mut DepthformerState::new(&cfg, 8), &ctrl, 4, &mut t1);
        let double = run(&w, &mut DepthformerState::new(&cfg, 8), &mirror0, 4, &mut t2);
        assert_eq!(single, double, "w = 0: batch 2 samples batch 1's tokens");
        assert!(max_diff(&t1, &t2) < 1e-5, "w = 0: batch 2 reproduces batch 1 log-probs");
        let m = Mrt3MirrorConfig { enabled: true, coarse_style: 1.2, fine_style: 0.4, cutoff: 2.5 };
        assert!((mirror_weight(&m, 2) - 0.8).abs() < 1e-6, "cutoff 2.5 gates q = 2 at 0.5");
        assert_eq!((mirror_weight(&m, 0), mirror_weight(&m, 3)), (1.2, 0.4), "coarse below, fine above");
        assert_eq!(mirror_weight(&Mrt3MirrorConfig { coarse_style: 2.0, ..m }, 0), 1.5, "styles clamp to 1.5");
        let mut lp1 = vec![1.0f32, 2.0, 3.0, 0.0];
        let mut lp2 = vec![3.0f32, 0.0, 1.0, 2.0];
        ops::log_softmax_inplace(&mut lp1);
        ops::log_softmax_inplace(&mut lp2);
        let dist = |a: &[f32]| a.iter().zip(&lp2).map(|(x, y)| (x - y).powi(2)).sum::<f32>().sqrt();
        let (away, toward) = (mirror_guidance(&lp1, &lp2, -0.5), mirror_guidance(&lp1, &lp2, 0.5));
        assert!(dist(&away) > dist(&lp1) && dist(&toward) < dist(&lp1), "negative pushes from live-ref, positive blends toward it");
        let mut st = DepthformerState::new(&cfg, 4);
        run(&w, &mut st, &ctrl, 3, &mut Vec::new());
        let n = st.enc_kv[0].batch_len();
        assert!(st.enc_kv[0].k[n..].iter().all(|&v| v == 0.0), "batch 1 untouched while Mirror is off");
        let toks = run(&w, &mut st, &Mrt3Control { mirror: m, ..ctrl.clone() }, 1, &mut Vec::new());
        assert!(st.mirror_was_active && toks[0].iter().all(|&t| (t as usize) < cfg.codec_codebook));
        let past = 3 * cfg.d_model; // slots 0..3 (positions before the toggle)
        for c in st.enc_kv.iter().chain(&st.temp_self_kv).chain(&st.temp_cross_kv) {
            assert_eq!(c.k[..past], c.k[n..n + past], "warm copy of past keys");
            assert_eq!(c.v[..past], c.v[n..n + past], "warm copy of past values");
        }
        run(&w, &mut st, &ctrl, 1, &mut Vec::new());
        assert!(!st.mirror_was_active, "Mirror off returns to batch 1");

        // 7. Forced silence.
        let mut st = DepthformerState::new(&cfg, 2);
        let toks = run(&w, &mut st, &Mrt3Control { forced_silence: true, ..ctrl.clone() }, 2, &mut Vec::new());
        assert!(toks.iter().all(|t| *t == SILENT) && st.prev_output_tokens == Some(SILENT), "forced silence");

        // 8. BF16 and Q8_0 weights step cleanly and track the F32 log-probs.
        let mut f32_trace = Vec::new();
        run(&w, &mut DepthformerState::new(&cfg, 6), &greedy, 1, &mut f32_trace);
        for precision in [Mrt3WeightPrecision::Bf16, Mrt3WeightPrecision::Q8_0] {
            let wq = Mrt3Weights::synthetic_for_test(&cfg, precision, 21).unwrap();
            let mut tq = Vec::new();
            let toks = run(&wq, &mut DepthformerState::new(&cfg, 6), &greedy, 3, &mut tq);
            assert!(toks.iter().flatten().all(|&t| (t as usize) < cfg.codec_codebook), "{precision:?} tokens");
            let err = f32_trace[0].iter().zip(&tq[0]).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(err < 0.1, "{precision:?} level-0 log-probs within 0.1 of F32 (err {err})");
        }
    }
}
