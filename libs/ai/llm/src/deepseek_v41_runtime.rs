//! Single-session CED execution. The encoder projects the first decoder
//! anchor even during prefill. Replaying a suffix reads those immutable rows.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use makepad_ai_loader::quant::{f8_e4m3_to_f32, f16_to_f32, f32_to_f16_rn};
use crate::engram::{CompressedVocab, EngramHistory, EngramHash, engram_gate_inject_f32};
use crate::pipeline::{CedKvDeltaPayload, TokenPrefetchPayload};
use crate::weights::{LoadedGgufWeights, GgufWeightLayout};
use crate::{
    Csa2Mode, DeepSeekV41Config, DeepSeekV41Tensors, GgufArray, LlamaError, LlamaModel, Result,
    mhc_collapse_cpu, mhc_post_scatter_cpu, mhc_pre_mix_cpu,
};

pub(crate) struct Stage {
    pub cfg: DeepSeekV41Config,
    pub weights: LoadedGgufWeights,
    pub tensors: DeepSeekV41Tensors,
    pub layers: Range<usize>,
}

impl Stage {
    pub fn anchor(&self, layer: usize) -> usize {
        self.cfg.csa2_modes[..=layer].iter().rposition(|&m| m == Csa2Mode::Full)
            .expect("validated CSA2 schedule starts with Full")
    }

    pub fn id(&self, name: &str) -> Result<crate::TensorId> {
        self.weights.require_tensor_id(self.tensors.get(name)
            .ok_or_else(|| LlamaError::format(format!("missing DeepSeek tensor {name}")))?)
    }

    fn rows(&self, name: &str, rows: Range<usize>) -> Result<Vec<f32>> {
        self.weights.ctx.tensor_rows_f32(self.id(name)?, rows).map_err(LlamaError::format)
    }

    fn vector(&self, name: &str) -> Result<Vec<f32>> {
        self.rows(name, 0..1)
    }

    fn project(&self, name: &str, x: &[f32]) -> Result<Vec<f32>> {
        let t = &self.weights.ctx.tensors()[self.id(name)?];
        self.project_rows(name, x, 0..t.ne[1] as usize)
    }

    fn project_rows(&self, name: &str, x: &[f32], rows: Range<usize>) -> Result<Vec<f32>> {
        let w = self.rows(name, rows.clone())?;
        if w.len() != x.len() * rows.len() {
            return Err(LlamaError::format(format!("incompatible projection {name}")));
        }
        Ok(w.chunks_exact(x.len()).map(|r| dot(r, x)).collect())
    }
}

pub(crate) struct Step<'a> {
    pub layers: Range<usize>,
    pub project_bridge: bool,
    pub pos: usize,
    pub token: u32,
    pub streams: &'a [f32],
    pub engrams: BTreeMap<usize, Vec<f32>>,
}

pub(crate) trait StageBackend: Send {
    fn run(&mut self, stage: &Stage, step: &Step<'_>) -> Result<Vec<f32>>;
    fn export(&self, stage: &Stage, anchor: usize, range: Range<usize>, selection: bool)
        -> Result<CedKvDeltaPayload>;
    fn import(&mut self, stage: &Stage, start: usize, delta: &CedKvDeltaPayload) -> Result<()>;
}

/// One local range and one sequence. Stage boundaries carry four f32 streams.
/// At a cut inside an anchor group, send the current row with its selection.
pub struct DeepSeekV41Runtime {
    pub(crate) stage: Stage,
    pub(crate) backend: Box<dyn StageBackend>,
    vocab: CompressedVocab,
    hashes: BTreeMap<usize, (EngramHash, EngramHistory)>,
    replay: VecDeque<(usize, Vec<f32>)>,
    next: usize,
}

impl DeepSeekV41Runtime {
    pub fn new(model: &LlamaModel) -> Result<Self> {
        Self::load_stage(model, 0..model.require_deepseek_v41()?.n_layers())
    }

    pub fn load_stage(model: &LlamaModel, layers: Range<usize>) -> Result<Self> {
        let cfg = model.require_deepseek_v41()?.clone();
        let layout = GgufWeightLayout::deepseek_v41_stage(model, layers.clone())?;
        let tensors = DeepSeekV41Tensors::from_model(model)?;
        let weights = match layout.map_and_load(&model.gguf, 0) {
            Some(w) => w,
            None => layout.allocate_and_load(&model.gguf)?,
        };
        let mut hashes = BTreeMap::new();
        for &i in &cfg.engram_layers {
            if layers.contains(&i) {
                hashes.insert(i, (cfg.engram_hash(i)?, EngramHistory::default()));
            }
        }
        let pieces = match model.gguf.get_value("tokenizer.ggml.tokens").and_then(|v| v.as_array()) {
            Some(GgufArray::String(pieces)) => pieces.as_slice(),
            _ if hashes.is_empty() => &[],
            _ => return Err(LlamaError::format("Engram requires tokenizer pieces")),
        };
        let bos = model.gguf.get_value("tokenizer.ggml.bos_token_id").and_then(|v| v.as_u32());
        let vocab = CompressedVocab::from_pieces(pieces.iter().map(|p| p.try_utf8().ok()), bos, |_| None);
        Ok(Self {
            stage: Stage { cfg, weights, tensors, layers },
            backend: Box::<Cpu>::default(), vocab, hashes, replay: VecDeque::new(), next: 0,
        })
    }

    /// Supply tokenizer-decoded, NFKC-normalized pieces before starting a sequence.
    pub fn set_compressed_vocab(&mut self, vocab: CompressedVocab) {
        self.vocab = vocab;
    }

    pub fn config(&self) -> &DeepSeekV41Config { &self.stage.cfg }
    pub fn weights(&self) -> &LoadedGgufWeights { &self.stage.weights }
    pub fn layers(&self) -> Range<usize> { self.stage.layers.clone() }

    /// Run the local intersection with either the encoder or decoder. The
    /// bridge owns both sides of the split. Only stage zero embeds a token.
    pub fn forward_stage(&mut self, token: u32, pos: usize, decoder: bool, input: &[f32]) -> Result<Vec<f32>> {
        self.forward_stage_with_engram(token, pos, decoder, input, BTreeMap::new())
    }

    /// The pipeline can hand over completed prefetch tickets by layer.
    /// Advance the same suffix history on misses and hits so a full prefetch
    /// queue can fall back to a synchronous gather without losing a token.
    pub fn forward_stage_with_engram(&mut self, token: u32, pos: usize, decoder: bool,
        input: &[f32], mut engrams: BTreeMap<usize, Vec<f32>>) -> Result<Vec<f32>> {
        let c = &self.stage.cfg;
        let split = c.num_encoder_layers;
        let local = &self.stage.layers;
        let layers = if decoder { split.max(local.start)..local.end }
            else { local.start..split.min(local.end) };
        if layers.is_empty() || pos >= c.context_length || token as usize >= c.n_vocab {
            return Err(LlamaError::format("invalid DeepSeek phase, position or token"));
        }
        if layers.start != 0 && input.len() != 4 * c.n_embd {
            return Err(LlamaError::format("expected four DeepSeek streams"));
        }
        if engrams.iter().any(|(i, rows)| !layers.contains(i) || !self.hashes.contains_key(i)
            || rows.len() != c.engram_dim * crate::engram::LOOKUPS) {
            return Err(LlamaError::format("invalid prefetched Engram rows"));
        }
        let mut histories = Vec::new();
        for (&i, (hash, history)) in self.hashes.range(layers.clone()) {
            let mut updated = *history;
            let rows = updated.push(TokenPrefetchPayload {
                token_id: token, seq_pos: pos as u32, session_id: 0, step_id: pos as u32,
            }, &self.vocab, hash);
            if let std::collections::btree_map::Entry::Vacant(slot) = engrams.entry(i) {
                let name = self.stage.tensors.name(&format!("blk.{i}.engram.embd.weight"));
                slot.insert(self.stage.weights.gather_host_rows_f32(name, &rows)?);
            }
            histories.push((i, updated));
        }
        let project_bridge = !decoder && local.contains(&split);
        let step = Step { layers, pos, token, streams: input, engrams, project_bridge };
        let out = self.backend.run(&self.stage, &step)?;
        for (i, history) in histories {
            self.hashes.get_mut(&i).unwrap().1 = history;
        }
        if project_bridge {
            self.replay.push_back((pos, out.clone()));
            while self.replay.len() > c.n_win { self.replay.pop_front(); }
        }
        Ok(out)
    }

    pub fn encoder_prefill(&mut self, tokens: &[u32]) -> Result<()> {
        for &token in tokens {
            self.forward_stage(token, self.next, false, &[])?;
            self.next += 1;
        }
        Ok(())
    }

    pub fn replay_rows(&self) -> impl Iterator<Item = (usize, &[f32])> {
        self.replay.iter().map(|(pos, x)| (*pos, x.as_slice()))
    }

    pub fn decoder_step(&mut self, pos: usize, streams: &[f32]) -> Result<Vec<f32>> {
        self.forward_stage(0, pos, true, streams)
    }

    pub fn bounded_replay(&mut self) -> Result<Vec<f32>> {
        let mut last = None;
        for i in 0..self.replay.len() {
            let (pos, row) = self.replay[i].clone();
            last = Some(self.decoder_step(pos, &row)?);
        }
        last.ok_or_else(|| LlamaError::format("empty encoder suffix"))
    }

    pub fn decode_step(&mut self, token: u32) -> Result<Vec<f32>> {
        let pos = self.next;
        let streams = self.forward_stage(token, pos, false, &[])?;
        let logits = self.decoder_step(pos, &streams)?;
        self.next += 1;
        Ok(logits)
    }

    pub fn export_kv_delta(&self, anchor: usize, range: Range<usize>, selection: bool)
        -> Result<CedKvDeltaPayload> {
        let c = self.config();
        if c.csa2_modes.get(anchor) != Some(&Csa2Mode::Full) || range.is_empty()
            || range.len() > u16::MAX as usize || range.end > c.context_length
            || (selection && range.len() != 1) {
            return Err(LlamaError::format("invalid CED export range"));
        }
        self.backend.export(&self.stage, anchor, range, selection)
    }

    /// Append projected rows in order. For an already populated position
    /// during replay, a one-row delta updates only the parent selection.
    pub fn import_kv_delta(&mut self, start: usize, delta: &CedKvDeltaPayload) -> Result<()> {
        let c = self.config();
        let n = delta.token_count as usize;
        let k = delta.topk_count as usize;
        if c.csa2_modes.get(delta.anchor_layer as usize) != Some(&Csa2Mode::Full)
            || n == 0 || start.saturating_add(n) > c.context_length
            || delta.kv_stride_bytes as usize != c.kv_stride_bytes()
            || delta.idx_stride_bytes as usize != 132 || delta.fp4_kv_bytes.len() != n * c.kv_stride_bytes()
            || delta.fp8_k_idx_bytes.len() != 132 * n || k > c.index_topk + c.n_win
            || (k != 0 && n != 1) || delta.topk_indices.len() != k
            || delta.topk_indices.iter().any(|&p| p < 0 || p as usize > start) {
            return Err(LlamaError::format("invalid DeepSeek CED delta"));
        }
        if k != 0 {
            let mut ids = delta.topk_indices.clone();
            ids.sort_unstable();
            ids.dedup();
            if ids.len() != k || k < c.index_topk.min(start + 1)
                || (start.saturating_add(1).saturating_sub(c.n_win)..=start)
                    .any(|p| ids.binary_search(&(p as i32)).is_err()) {
                return Err(LlamaError::format("invalid CSA2 selection"));
            }
        }
        self.backend.import(&self.stage, start, delta)
    }
}

pub(crate) fn delta_payload(anchor: usize, kv_stride: usize, kv: Vec<u8>, index: Vec<u8>,
    selected: Vec<i32>) -> CedKvDeltaPayload {
    CedKvDeltaPayload {
        anchor_layer: anchor as u16, flags: 0, token_count: (index.len() / 132) as u16,
        kv_stride_bytes: kv_stride as u16, idx_stride_bytes: 132, topk_count: selected.len() as u16,
        fp4_kv_bytes: kv, fp8_k_idx_bytes: index, topk_indices: selected,
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn rms(x: &mut [f32], w: &[f32], eps: f32) {
    let inv = (dot(x, x) / x.len() as f32 + eps).sqrt().recip();
    for (x, w) in x.iter_mut().zip(w) { *x *= inv * w; }
}

fn rotate(x: &mut [f32], pos: usize, base: f32) {
    let (a, b) = x.split_at_mut(32);
    for j in 0..32 {
        let (sin, cos) = (pos as f32 * base.powf(-(j as f32) / 32.0)).sin_cos();
        (a[j], b[j]) = (a[j] * cos - b[j] * sin, b[j] * cos + a[j] * sin);
    }
}

const FP4: [f32; 8] = [0., 0.5, 1., 1.5, 2., 3., 4., 6.];

fn nearest(x: f32, values: &[f32]) -> u8 {
    let i = values.partition_point(|&v| v < x);
    if i == 0 { return 0; }
    if i == values.len() { return (i - 1) as u8; }
    let mid = (values[i - 1] + values[i]) * 0.5;
    (if x > mid || (x == mid && i % 2 == 0) { i } else { i - 1 }) as u8
}

#[derive(Default)]
struct Cache {
    kv: Vec<u8>,
    index: Vec<u8>,
    selected: Vec<i32>,
    selected_at: Option<usize>,
}

impl Cache {
    fn append(&mut self, pos: usize, kv: &[f32], idx: &[f32]) -> Result<()> {
        if pos != self.index.len() / 132 {
            return Err(LlamaError::format("noncontiguous CSA2 append"));
        }
        let fp8: [f32; 127] = std::array::from_fn(|i| f8_e4m3_to_f32(i as u8));
        let peak = |x: &[f32]| x.iter().map(|v| v.abs()).fold(0., f32::max);
        let mut packed = [0u8; 288];
        for (g, group) in kv[..512].chunks_exact(16).enumerate() {
            let code = nearest(peak(group) / 6., &fp8);
            packed[256 + g] = code;
            let inv = if code == 0 { 0. } else { fp8[code as usize].recip() };
            for (j, x) in group.iter().enumerate() {
                let nibble = nearest(x.abs() * inv, &FP4) | ((x.is_sign_negative() as u8) << 3);
                packed[g * 8 + j / 2] |= nibble << ((j % 2) * 4);
            }
        }
        self.kv.extend(packed);
        for &x in &kv[512..] { self.kv.extend(f32_to_f16_rn(x).to_le_bytes()); }
        let scale = match peak(idx) { 0. => 1., x => x / 448. };
        for x in idx {
            self.index.push(nearest(x.abs() / scale, &fp8) | ((x.is_sign_negative() as u8) << 7));
        }
        self.index.extend(scale.to_le_bytes());
        Ok(())
    }

    fn select(&mut self, c: &DeepSeekV41Config, pos: usize, mode: Csa2Mode, q: &[f32], w: &[f32])
        -> Result<()> {
        if pos >= self.index.len() / 132 {
            return Err(LlamaError::format("missing CED cache row"));
        }
        if pos + 1 <= c.index_topk + c.n_win {
            self.selected = (0..=pos as i32).collect();
        } else {
            if mode != Csa2Mode::Full && self.selected_at != Some(pos) {
                return Err(LlamaError::format("missing parent CSA2 selection"));
            }
            if mode == Csa2Mode::Reuse { return Ok(()); }
            let mut scored = Vec::new();
            let mut score = |p: i32| {
                let row = &self.index[p as usize * 132..][..132];
                let scale = f32::from_le_bytes(row[128..].try_into().unwrap());
                let key: [f32; 128] = std::array::from_fn(|i| f8_e4m3_to_f32(row[i]) * scale);
                let value = q.chunks_exact(128).zip(w)
                    .map(|(head, weight)| dot(head, &key).max(0.) * weight).sum::<f32>();
                scored.push((p, value));
            };
            if mode == Csa2Mode::Full {
                for p in 0..=pos as i32 { score(p); }
            } else {
                for &p in &self.selected { score(p); }
            }
            scored.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            self.selected = scored.iter().take(c.index_topk).map(|s| s.0).collect();
            for p in pos + 1 - c.n_win..=pos {
                if !self.selected.contains(&(p as i32)) { self.selected.push(p as i32); }
            }
        }
        self.selected_at = Some(pos);
        Ok(())
    }

    fn attend(&self, c: &DeepSeekV41Config, q: &[f32]) -> Vec<f32> {
        let mut out = vec![0.; 64 * 512];
        let mut maxima = [f32::NEG_INFINITY; 64];
        let mut sums = [0.; 64];
        let scale = ((q.len() / 64) as f32).sqrt().recip();
        for &p in &self.selected {
            let row = &self.kv[p as usize * c.kv_stride_bytes()..][..c.kv_stride_bytes()];
            let mut kv = [0.; 576];
            for g in 0..32 {
                let d = f8_e4m3_to_f32(row[256 + g]);
                for i in g * 16..g * 16 + 16 {
                    let code = row[i / 2] >> (4 * (i % 2));
                    kv[i] = FP4[(code & 7) as usize] * if code & 8 == 0 { d } else { -d };
                }
            }
            for (i, pair) in row[288..].chunks_exact(2).enumerate() {
                kv[512 + i] = f16_to_f32(u16::from_le_bytes([pair[0], pair[1]]));
            }
            for (h, dst) in out.chunks_exact_mut(512).enumerate() {
                let mut score = dot(&q[h * 512..][..512], &kv[..512]);
                if c.d_rope_separate {
                    score += dot(&q[32768 + h * 64..][..64], &kv[512..]);
                }
                score *= scale;
                let next = score.max(maxima[h]);
                let old = (maxima[h] - next).exp();
                let new = (score - next).exp();
                maxima[h] = next;
                sums[h] = sums[h] * old + new;
                for i in 0..512 { dst[i] = dst[i] * old + kv[i] * new; }
            }
        }
        for (dst, sum) in out.chunks_exact_mut(512).zip(sums) {
            for x in dst { *x /= sum; }
        }
        out
    }
}

fn route(c: &DeepSeekV41Config, logits: &[f32], bias: &[f32]) -> Vec<(usize, f32)> {
    let mut scores: Vec<_> = logits.iter().enumerate().map(|(id, &x)| {
        let v = if x < -20. { (x * 0.5).exp() } else if x > 20. { x.sqrt() }
            else { x.exp().ln_1p().sqrt() };
        (id, v)
    }).collect();
    scores.sort_unstable_by(|a,b| (b.1 + bias[b.0]).total_cmp(&(a.1 + bias[a.0])).then(a.0.cmp(&b.0)));
    scores.truncate(c.top_k);
    let sum = scores.iter().map(|s| s.1).sum::<f32>().max(1e-20);
    for (_, weight) in &mut scores { *weight = *weight / sum * c.routed_scaling_factor; }
    scores
}

fn swiglu(gate: f32, up: f32, limit: f32) -> f32 {
    let (g, u) = if limit > 0. { (gate.min(limit), up.clamp(-limit, limit)) } else { (gate, up) };
    g / (1. + (-g).exp()) * u
}

impl Stage {
    fn moe(&self, i: usize, x: &[f32]) -> Result<Vec<f32>> {
        let c = &self.cfg;
        let logits = self.project(&format!("blk.{i}.ffn_gate_inp.weight"), x)?;
        let routes = route(c, &logits, &self.vector(&format!("blk.{i}.exp_probs_b"))?);
        let mut y = vec![0.; c.n_embd];
        let merged = format!("blk.{i}.ffn_gate_up_exps.weight");
        for (id, weight) in routes.into_iter().chain([(c.n_experts, 1.)]) {
            let (suffix, e) = if id == c.n_experts { ("shexp", 0) } else { ("exps", id) };
            let name = |part: &str| format!("blk.{i}.ffn_{part}_{suffix}.weight");
            let (gate, up) = if id != c.n_experts && self.tensors.get(&merged).is_some() {
                let mut gu = self.project_rows(&merged, x, e * 2 * c.n_ff..(e + 1) * 2 * c.n_ff)?;
                let up = gu.split_off(c.n_ff);
                (gu, up)
            } else {
                let rows = e * c.n_ff..(e + 1) * c.n_ff;
                (self.project_rows(&name("gate"), x, rows.clone())?, self.project_rows(&name("up"), x, rows)?)
            };
            let act: Vec<_> = gate.into_iter().zip(up).map(|(g, u)| swiglu(g, u, c.swiglu_limit)).collect();
            let down = self.project_rows(&name("down"), &act, e * c.n_embd..(e + 1) * c.n_embd)?;
            for (dst, val) in y.iter_mut().zip(down) { *dst += weight * val; }
        }
        Ok(y)
    }

    fn mix(&self, i: usize, part: &str, streams: &[f32]) -> Result<Vec<f32>> {
        let pre = self.vector(&format!("blk.{i}.hc_{part}_pre.weight"))?;
        let mut x = mhc_pre_mix_cpu(streams, &pre, self.cfg.n_embd, 4, 1, false);
        rms(&mut x, &self.vector(&format!("blk.{i}.{part}_norm.weight"))?, self.cfg.rms_norm_eps);
        Ok(x)
    }

    fn scatter(&self, i: usize, part: &str, streams: &[f32], y: &[f32]) -> Result<Vec<f32>> {
        let res = self.vector(&format!("blk.{i}.hc_{part}_res.weight"))?;
        let post = self.vector(&format!("blk.{i}.hc_{part}_post.weight"))?;
        Ok(mhc_post_scatter_cpu(streams, y, &res, &post, self.cfg.n_embd, 4, 1, false))
    }

    fn append(&self, cache: &mut Cache, i: usize, pos: usize, x: &[f32]) -> Result<()> {
        let mut kv = self.project(&format!("blk.{i}.attn_kv.weight"), x)?;
        let norm = format!("blk.{i}.attn_kv_a_norm.weight");
        if self.tensors.get(&norm).is_some() {
            rms(&mut kv[..512], &self.vector(&norm)?, self.cfg.rms_norm_eps);
        }
        let start = kv.len() - 64;
        rotate(&mut kv[start..], pos, self.cfg.rope_freq_base);
        let key = self.project(&format!("blk.{i}.attn_idx_k.weight"), x)?;
        cache.append(pos, &kv, &key)
    }

    fn attention(&self, cache: &mut Cache, i: usize, pos: usize, x: &[f32]) -> Result<Vec<f32>> {
        let c = &self.cfg;
        let name = |part: &str| format!("blk.{i}.attn_{part}.weight");
        let mut low = self.project(&name("q_a"), x)?;
        rms(&mut low, &self.vector(&name("q_a_norm"))?, c.rms_norm_eps);
        let mut q = self.project(&name("q_b"), &low)?;
        for h in 0..64 {
            let start = if c.d_rope_separate { 32768 + h * 64 } else { h * 512 + 448 };
            rotate(&mut q[start..start + 64], pos, c.rope_freq_base);
        }
        let mode = c.csa2_modes[i];
        if mode != Csa2Mode::Reuse && pos + 1 > c.index_topk + c.n_win {
            cache.select(c, pos, mode, &self.project(&name("idx_q"), &low)?, &self.project(&name("idx_w"), x)?)?;
        } else {
            cache.select(c, pos, mode, &[], &[])?;
        }
        let attn = cache.attend(c, &q);
        let mut grouped = Vec::with_capacity(c.o_groups * c.o_lora_rank);
        for (g, row) in attn.chunks_exact(attn.len() / c.o_groups).enumerate() {
            grouped.extend(self.project_rows(&name("output_a"), row, g * c.o_lora_rank..(g + 1) * c.o_lora_rank)?);
        }
        self.project(&name("output_b"), &grouped)
    }
}

#[derive(Default)]
struct Cpu {
    anchors: BTreeMap<usize, Cache>,
}

impl StageBackend for Cpu {
    fn run(&mut self, stage: &Stage, step: &Step<'_>) -> Result<Vec<f32>> {
        let c = &stage.cfg;
        let mut streams = if step.layers.start == 0 {
            let t = step.token as usize;
            stage.rows("token_embd.weight", t..t + 1)?.repeat(4)
        } else {
            step.streams.to_vec()
        };
        let collapse = |s: &[f32]| mhc_collapse_cpu(s, c.n_embd, 4, 1, 0.25);
        for i in step.layers.clone() {
            if let Some(rows) = step.engrams.get(&i) {
                let name = |part: &str| format!("blk.{i}.engram.{part}.weight");
                let post = stage.vector(&name("post"))?;
                engram_gate_inject_f32(&collapse(&streams), &stage.project(&name("k_proj"), rows)?,
                    &stage.project(&name("v_proj"), rows)?, &stage.vector(&name("q_norm"))?,
                    &stage.vector(&name("k_norm"))?, post.as_slice().try_into().unwrap(), &mut streams)
                    .map_err(LlamaError::format)?;
            }
            let x = stage.mix(i, "attn", &streams)?;
            let anchor = stage.anchor(i);
            let cache = self.anchors.entry(anchor).or_default();
            if i == anchor && i != c.num_encoder_layers { stage.append(cache, i, step.pos, &x)?; }
            let y = stage.attention(cache, i, step.pos, &x)?;
            streams = stage.scatter(i, "attn", &streams, &y)?;
            let ffn = stage.moe(i, &stage.mix(i, "ffn", &streams)?)?;
            streams = stage.scatter(i, "ffn", &streams, &ffn)?;
        }
        if step.project_bridge {
            let i = c.num_encoder_layers;
            let mut x = stage.mix(i, "attn", &streams)?;
            if stage.tensors.get("enc_output_norm.weight").is_some() {
                x = collapse(&streams);
                rms(&mut x, &stage.vector("enc_output_norm.weight")?, c.rms_norm_eps);
            }
            stage.append(self.anchors.entry(i).or_default(), i, step.pos, &x)?;
        }
        if step.layers.end == c.n_layers() {
            let mut x = collapse(&streams);
            rms(&mut x, &stage.vector("output_norm.weight")?, c.rms_norm_eps);
            return stage.project("output.weight", &x);
        }
        Ok(streams)
    }

    fn export(&self, stage: &Stage, anchor: usize, range: Range<usize>, selection: bool)
        -> Result<CedKvDeltaPayload> {
        let cache = self.anchors.get(&anchor).ok_or_else(|| LlamaError::format("unknown anchor"))?;
        let stride = stage.cfg.kv_stride_bytes();
        if range.end > cache.index.len() / 132 || (selection && cache.selected_at != Some(range.start)) {
            return Err(LlamaError::format("unpopulated CED row or selection"));
        }
        Ok(delta_payload(anchor, stride, cache.kv[range.start * stride..range.end * stride].to_vec(),
            cache.index[range.start * 132..range.end * 132].to_vec(),
            if selection { cache.selected.clone() } else { Vec::new() }))
    }

    fn import(&mut self, _: &Stage, start: usize, delta: &CedKvDeltaPayload) -> Result<()> {
        let cache = self.anchors.entry(delta.anchor_layer as usize).or_default();
        if start == cache.index.len() / 132 {
            cache.kv.extend(&delta.fp4_kv_bytes);
            cache.index.extend(&delta.fp8_k_idx_bytes);
        } else if start > cache.index.len() / 132 || delta.topk_count == 0 {
            return Err(LlamaError::format("noncontiguous CED delta"));
        }
        cache.selected.clone_from(&delta.topk_indices);
        cache.selected_at = (!cache.selected.is_empty()).then_some(start);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MiniDeepSeekV41;

    #[test]
    fn deepseek_v41_selection_and_routing() -> Result<()> {
        let mut c = DeepSeekV41Config::mini();
        c.index_topk = 2;
        let mut cache = Cache::default();
        for p in 0..7 {
            let mut k = [0.; 128];
            k[0] = p as f32;
            cache.append(p, &[0.; 512], &k)?;
        }
        let mut q = [0.; 128];
        q[0] = 1.;
        cache.select(&c, 6, Csa2Mode::Full, &q, &[-1.])?;
        assert_eq!(cache.selected, [0, 1, 5, 6]);
        cache.select(&c, 6, Csa2Mode::Reindex, &q, &[1.])?;
        assert_eq!(cache.selected, [6, 5]);
        cache.select(&c, 6, Csa2Mode::Reuse, &[], &[])?;
        assert_eq!(cache.selected, [6, 5]);
        let routes = route(&c, &[0., 0., -1.], &[0., 0., 1.]);
        assert_eq!((routes[0].0, routes[1].0), (2, 0));
        assert!(routes[0].1 < routes[1].1);
        assert!((routes[0].1 + routes[1].1 - 1.5).abs() < 1e-6);
        assert_eq!(swiglu(100., -50., 10.), swiglu(10., -10., 0.));
        Ok(())
    }

    #[test]
    fn deepseek_v41_stage_delta_and_suffix() -> Result<()> {
        fn assert_send<T: Send>() {}
        assert_send::<DeepSeekV41Runtime>();
        let fixture = MiniDeepSeekV41::new()?;
        let model = LlamaModel::load(fixture.path())?;
        let mut full = DeepSeekV41Runtime::new(&model)?;
        let mut stages = [0..1, 1..2, 2..3, 3..5, 5..6, 6..7, 7..8].into_iter()
            .map(|r| DeepSeekV41Runtime::load_stage(&model, r)).collect::<Result<Vec<_>>>()?;
        let tokens = [3, 5, 7];
        full.encoder_prefill(&tokens)?;
        assert_eq!(full.replay_rows().map(|r| r.0).collect::<Vec<_>>(), [1, 2]);
        let delta = full.export_kv_delta(4, 0..3, false)?;
        assert_eq!(delta.fp4_kv_bytes.len(), 3 * 288);
        for (pos, &token) in tokens.iter().enumerate() {
            let mut streams = Vec::new();
            for j in 0..4 {
                if j > 0 {
                    let parent = stages[j - 1].export_kv_delta(0, pos..pos + 1, true)?;
                    stages[j].import_kv_delta(pos, &parent)?;
                }
                streams = stages[j].forward_stage(token, pos, false, &streams)?;
            }
        }
        assert_eq!(stages[3].export_kv_delta(4, 0..3, false)?, delta);
        for tail in &mut stages[4..] {
            tail.import_kv_delta(0, &delta)?;
            assert!(tail.import_kv_delta(0, &delta).is_err());
        }
        let mut last = Vec::new();
        for (pos, row) in full.replay_rows() {
            last = stages[3].decoder_step(pos, row)?;
            for j in 4..7 {
                let selected = stages[j - 1].export_kv_delta(4, pos..pos + 1, true)?;
                assert_eq!(selected.topk_indices, (0..=pos as i32).collect::<Vec<_>>());
                stages[j].import_kv_delta(pos, &selected)?;
                last = stages[j].decoder_step(pos, &last)?;
            }
        }
        assert_eq!(last, full.bounded_replay()?);
        assert!(last.iter().all(|v| v.is_finite()) && last.iter().any(|v| v.abs() > 0.01));
        Ok(())
    }
}
