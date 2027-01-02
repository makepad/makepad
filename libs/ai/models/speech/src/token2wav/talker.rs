//! Single-codebook MiniCPM Talker. Text and acoustic IDs refer to different
//! embedding tables. The Llama wrapper's token_embd and tokenizer are unused.

use super::{Device, Result, Weights, ACOUSTIC_EOS, TEXT_VOCAB};
use makepad_ai_loader::quant::{f16_to_f32, f32_to_f16_rn};
use std::path::Path;

const WIDTH: usize = 768;
const FF: usize = 3072;
const THINKER: usize = 2048;
const LAYERS: usize = 20;
const HEAD: usize = 64;
const CODES: usize = ACOUSTIC_EOS as usize + 1;
const TEXT_EOS: u32 = 248101;
const AUDIO_BOS: u32 = 248100;
const CHUNK: usize = 10;
const PREFILL: usize = CHUNK + 2;
// The streaming model's sliding attention window. Extra slots let all keys
// in a batched prefill be written before the oldest query reads its window.
const WINDOW: usize = 300;
const SLOTS: usize = WINDOW + PREFILL;
const KV: usize = LAYERS * SLOTS * 2 * WIDTH;

#[derive(Clone, Copy, Default)]
struct Block {
    attn_norm: u32,
    q: u32,
    k: u32,
    v: u32,
    out: u32,
    ffn_norm: u32,
    gate: u32,
    up: u32,
    down: u32,
}

const _: () = assert!(std::mem::size_of::<Block>() <= 36 && !std::mem::needs_drop::<Block>());

// All offsets are absolute bytes from the start of the corresponding GGUF.
// Resolve once at load so neither backend constructs names during decoding.
#[cfg_attr(test, derive(Default))]
struct Layout {
    blocks: [Block; LAYERS],
    text: u32,
    code: u32,
    norm: u32,
    head: u32,
    linear1: u32,
    bias1: u32,
    linear2: u32,
    bias2: u32,
}

impl Layout {
    fn load(model: &Weights, projector: &Weights) -> Result<Self> {
        if model.bytes().len() > u32::MAX as usize || projector.bytes().len() > u32::MAX as usize {
            return Err("Talker GGUF exceeds the 32-bit weight address space".into());
        }
        for (key, expected) in [
            ("llama.block_count", LAYERS), ("llama.embedding_length", WIDTH),
            ("llama.feed_forward_length", FF), ("llama.rope.dimension_count", HEAD),
            ("llama.attention.head_count", WIDTH / HEAD),
            ("llama.attention.head_count_kv", WIDTH / HEAD),
        ] {
            if model.file.get_value(key).and_then(|v| v.as_u32()) != Some(expected as u32) {
                return Err(format!("expected Talker {key} = {expected}"));
            }
        }
        if model.scalar("llama.rope.freq_base")? != 10000.0
            || model.scalar("llama.attention.layer_norm_rms_epsilon")? != 1e-6
        {
            return Err("unsupported Talker RoPE base or RMSNorm epsilon".into());
        }
        let mut blocks = [Block::default(); LAYERS];
        for (i, block) in blocks.iter_mut().enumerate() {
            let norm = |key| model.offset(&format!("blk.{i}.{key}.weight"), &[WIDTH]);
            let mat = |key, n, m| model.offset16(&format!("blk.{i}.{key}.weight"), &[n, m]);
            *block = Block {
                attn_norm: norm("attn_norm")? as u32,
                q: mat("attn_q", WIDTH, WIDTH)? as u32,
                k: mat("attn_k", WIDTH, WIDTH)? as u32,
                v: mat("attn_v", WIDTH, WIDTH)? as u32,
                out: mat("attn_output", WIDTH, WIDTH)? as u32,
                ffn_norm: norm("ffn_norm")? as u32,
                gate: mat("ffn_gate", WIDTH, FF)? as u32,
                up: mat("ffn_up", WIDTH, FF)? as u32,
                down: mat("ffn_down", FF, WIDTH)? as u32,
            };
        }
        // Both files contain the semantic projection. Detect a mismatched
        // checkpoint before using the smaller file as the sole projector.
        for (key, n) in [("linear1", THINKER), ("linear2", WIDTH)] {
            if model.f16(&format!("projector_semantic.{key}.weight"), &[n, WIDTH])?
                != projector.f16(&format!("{key}.weight"), &[n, WIDTH])?
                || model.f32(&format!("projector_semantic.{key}.bias"), &[WIDTH])?
                    != projector.f32(&format!("{key}.bias"), &[WIDTH])?
            {
                return Err(format!("Talker semantic projector mismatch at {key}"));
            }
        }
        Ok(Self {
            blocks,
            text: model.offset16("emb_text.weight", &[WIDTH, TEXT_VOCAB as usize])? as u32,
            code: model.offset16("emb_code.0.weight", &[WIDTH, CODES])? as u32,
            norm: model.offset("output_norm.weight", &[WIDTH])? as u32,
            head: model.offset16("head_code.0.weight", &[WIDTH, CODES])? as u32,
            linear1: projector.offset16("linear1.weight", &[THINKER, WIDTH])? as u32,
            bias1: projector.offset("linear1.bias", &[WIDTH])? as u32,
            linear2: projector.offset16("linear2.weight", &[WIDTH, WIDTH])? as u32,
            bias2: projector.offset("linear2.bias", &[WIDTH])? as u32,
        })
    }
}

struct Pending {
    rows: [u32; PREFILL],
    hidden: Vec<f32>,
}

impl Pending {
    fn new() -> Self {
        Self { rows: [0; PREFILL], hidden: Vec::with_capacity(CHUNK * THINKER) }
    }

    fn len(&self) -> usize {
        self.hidden.len() / THINKER
    }

    fn push(&mut self, text: u32, id: u32, hidden: &[f32]) -> Result<()> {
        if id >= TEXT_VOCAB {
            return Err(format!("Talker text ID {id} is outside 0..{TEXT_VOCAB}"));
        }
        if hidden.len() != THINKER || !hidden.iter().all(|v| v.is_finite()) {
            return Err("Talker expects 2048 finite Thinker activations per spoken token".into());
        }
        let n = self.len();
        if n == CHUNK {
            return Err("drain the pending Talker chunk before pushing more text".into());
        }
        self.rows[n] = row(text, id);
        self.hidden.extend_from_slice(hidden);
        Ok(())
    }

    fn prepare(&mut self, text: u32, finishing: bool) -> usize {
        let mut n = self.len();
        if finishing {
            self.rows[n] = row(text, TEXT_EOS);
            n += 1;
        }
        self.rows[n] = row(text, AUDIO_BOS);
        n + 1
    }
}

fn row(base: u32, id: u32) -> u32 {
    base + id * (WIDTH * 2) as u32
}

enum Decoder {
    Cpu { model: Weights, projector: Weights, kv: Vec<u16> },
    #[cfg(target_os = "macos")]
    Metal(metal::Decoder),
    #[cfg(test)]
    SingleCode,
}

pub(super) struct Talker {
    decoder: Decoder,
    layout: Layout,
    sampler: Sampler,
    pending: Pending,
    position: usize,
    last_code: Option<u32>,
    remaining: usize,
    logits: Vec<f32>,
}

impl Talker {
    pub(super) fn load(root: &Path, device: &Device) -> Result<Self> {
        let model = Weights::open(&root.join(super::TALKER), "llama")?;
        let projector = Weights::open(&root.join(super::PROJECTOR), "minicpmo-projector")?;
        let layout = Layout::load(&model, &projector)?;
        let decoder = match device {
            #[cfg(target_os = "macos")]
            Device::Metal(rt) => Decoder::Metal(metal::Decoder::new(rt.clone(), model, projector)?),
            Device::Cpu => Decoder::Cpu { model, projector, kv: vec![0; KV] },
        };
        let talker = Self::new(decoder, layout);
        #[cfg(target_os = "macos")]
        if let Decoder::Metal(gpu) = &talker.decoder {
            let mut probe = [0.; CODES];
            let bos = row(talker.layout.text, AUDIO_BOS);
            gpu.forward(&talker.layout, 0, &[bos], &[], &mut probe)?;
            if !probe.iter().all(|v| v.is_finite()) {
                return Err("non-finite Talker BOS logits".into());
            }
        }
        Ok(talker)
    }

    fn new(decoder: Decoder, layout: Layout) -> Self {
        Self {
            decoder, layout, sampler: Sampler::new(), pending: Pending::new(),
            position: 0, last_code: None, remaining: 0, logits: vec![0.0; CODES],
        }
    }

    pub(super) fn reset(&mut self) {
        self.position = 0;
        self.last_code = None;
        self.pending.hidden.clear();
        self.sampler = Sampler::new();
        self.remaining = 0;
    }

    pub(super) fn push(&mut self, token_id: u32, hidden: &[f32]) -> Result<()> {
        if self.last_code.is_some() {
            return Err("drain active Talker audio before pushing more text".into());
        }
        self.pending.push(self.layout.text, token_id, hidden)
    }

    pub(super) fn next_code(&mut self, finishing: bool, flushing_chunk: bool) -> Result<Option<u32>> {
        let n = if let Some(code) = self.last_code {
            if self.remaining == 0 {
                return Err("Talker failed to emit acoustic EOS within its text-length budget".into());
            }
            self.pending.rows[0] = row(self.layout.code, code);
            1
        } else {
            let words = self.pending.len();
            // TURN_END can follow a flushed slot with no new words. The
            // Talker still needs TEXT_EOS to release its last syllables.
            if words == 0 && (!finishing || self.position == 0) {
                return Ok(finishing.then_some(ACOUSTIC_EOS));
            }
            if words < CHUNK && !finishing && !flushing_chunk {
                return Ok(None);
            }
            // The publisher's per-chunk speech budget prevents a runaway
            // sampling loop if a corrupt model never emits acoustic EOS.
            self.remaining = (30 * words).max(75);
            self.pending.prepare(self.layout.text, finishing)
        };
        let rows = &self.pending.rows[..n];
        let hidden = &self.pending.hidden;
        match &mut self.decoder {
            Decoder::Cpu { model, projector, kv } => {
                let mut x = [0.0; WIDTH];
                for (i, &offset) in rows.iter().enumerate() {
                    let state = hidden.get(i * THINKER..(i + 1) * THINKER);
                    embed(model, projector, &self.layout, offset, state, &mut x)?;
                    cpu_step(model, &self.layout, kv, self.position + i, &mut x)?;
                }
                let mut norm = [0.0; WIDTH];
                rms_norm(model.bytes(), self.layout.norm, &x, &mut norm);
                linear(model, self.layout.head, None, &norm, &mut self.logits)?;
            }
            #[cfg(target_os = "macos")]
            Decoder::Metal(gpu) => {
                gpu.forward(&self.layout, self.position, rows, hidden, &mut self.logits)?;
            }
            #[cfg(test)]
            Decoder::SingleCode => {
                let id = if self.last_code.is_none() { 1 } else { ACOUSTIC_EOS };
                self.logits.fill(-1000.);
                self.logits[id as usize] = 1000.;
            }
        }
        self.position += n;
        self.pending.hidden.clear();
        self.remaining -= 1;
        let code = self.sampler.sample(&mut self.logits)?;
        self.last_code = (code != ACOUSTIC_EOS).then_some(code);
        // EOS terminates the current text chunk. Keep its KV for the next
        // chunk but never append EOS to the acoustic history or waveform.
        Ok(if code == ACOUSTIC_EOS && !finishing { None } else { Some(code) })
    }
}

const TOP_K: usize = 25;

struct Sampler {
    history: [u32; 16],
    generated: usize,
    rng: u32,
}

impl Sampler {
    fn new() -> Self {
        Self { history: [0; 16], generated: 0, rng: 0x7d683a97 }
    }

    fn sample(&mut self, logits: &mut [f32]) -> Result<u32> {
        for &id in self.history.iter().take(self.generated) {
            let score = &mut logits[id as usize];
            *score = if *score < 0.0 { *score * 1.05 } else { *score / 1.05 };
        }
        let mut top = [(f32::NEG_INFINITY, 0usize); TOP_K];
        for (i, &score) in logits.iter().enumerate() {
            if !score.is_finite() {
                return Err("non-finite Talker logit".into());
            }
            if score <= top[TOP_K - 1].0 {
                continue;
            }
            let mut j = TOP_K - 1;
            while j > 0 && score > top[j - 1].0 {
                top[j] = top[j - 1];
                j -= 1;
            }
            top[j] = (score, i);
        }
        let mut total = 0.0;
        for v in logits.iter_mut() {
            *v = ((*v - top[0].0) / 0.8).exp();
            total += *v;
        }
        let mut rng = self.rng;
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        self.rng = rng;
        let u = (rng >> 8) as f32 * (1.0 / 16777216.0);
        let mut id = top[0].1;
        if self.generated == 0 {
            let mut draw = u * total;
            for (i, &p) in logits.iter().enumerate() {
                draw -= p;
                if draw < 0.0 {
                    id = i;
                    break;
                }
            }
        } else {
            // Nucleus filtering precedes top-k, so the denominator above
            // includes every code. Always retain at least three candidates.
            let mut mass = 0.0;
            let mut keep = 0;
            for &(_, i) in &top {
                mass += logits[i];
                keep += 1;
                if keep >= 3 && mass >= 0.85 * total {
                    break;
                }
            }
            let mut draw = u * mass;
            for &(_, i) in &top[..keep] {
                draw -= logits[i];
                if draw < 0.0 {
                    id = i;
                    break;
                }
            }
        }
        if id != ACOUSTIC_EOS as usize {
            self.history[self.generated % self.history.len()] = id as u32;
            self.generated += 1;
        }
        Ok(id as u32)
    }
}

fn linear(w: &Weights, offset: u32, bias: Option<u32>, x: &[f32], y: &mut [f32]) -> Result<()> {
    let matrix = w.f16_at(offset as usize, x.len() * y.len())?;
    #[cfg(any(feature = "moonshine", feature = "voiceprint"))]
    makepad_ai_cpu_matrix::gemm_f16_acc_f32(x, matrix, [1, y.len(), x.len()], y)
        .map_err(|e| format!("Talker matrix product failed: {e:?}"))?;
    #[cfg(not(any(feature = "moonshine", feature = "voiceprint")))]
    for (out, row) in y.iter_mut().zip(matrix.chunks_exact(x.len())) {
        let mut sum = [0.0; 8];
        for (a, b) in x.chunks_exact(8).zip(row.chunks_exact(8)) {
            for j in 0..8 {
                sum[j] += a[j] * f16_to_f32(b[j]);
            }
        }
        *out = sum.iter().sum::<f32>();
    }
    if let Some(b) = bias {
        for (out, &value) in y.iter_mut().zip(w.bytes()[b as usize..].as_chunks::<4>().0) {
            *out += f32::from_le_bytes(value);
        }
    }
    Ok(())
}

fn embed(w: &Weights, projector: &Weights, spec: &Layout, offset: u32,
    hidden: Option<&[f32]>, x: &mut [f32]) -> Result<()>
{
    let mut scale = 0.0;
    if let Some(hidden) = hidden {
        let mut relu = [0.0; WIDTH];
        linear(projector, spec.linear1, Some(spec.bias1), hidden, &mut relu)?;
        for f in &mut relu {
            *f = f.max(0.0);
        }
        linear(projector, spec.linear2, Some(spec.bias2), &relu, x)?;
        scale = x.iter().map(|f| f * f).sum::<f32>().sqrt().max(1e-12).recip();
    }
    for (v, &b) in x.iter_mut().zip(w.f16_at(offset as usize, WIDTH)?) {
        *v = f16_to_f32(b) + scale * *v;
    }
    Ok(())
}

fn rms_norm(w: &[u8], offset: u32, x: &[f32], y: &mut [f32]) {
    let factor = (x.iter().map(|v| v * v).sum::<f32>() / WIDTH as f32 + 1e-6).sqrt().recip();
    let weights = w[offset as usize..].as_chunks::<4>().0;
    for ((out, &a), &b) in y.iter_mut().zip(x).zip(weights) {
        *out = a * factor * f32::from_le_bytes(b);
    }
}

fn attend(q: &mut [f32], k: &mut [f32], v: &[f32], kv: &mut [u16], pos: usize, out: &mut [f32]) {
    let slot = (pos % SLOTS) * 2 * WIDTH;
    for i in 0..HEAD / 2 {
        let phase = pos as f32 * 10000.0_f32.powf(-(i as f32) / (HEAD / 2) as f32);
        let (s, c) = phase.sin_cos();
        // GGUF Q/K rows already have adjacent real and imaginary lanes.
        for vector in [&mut *q, &mut *k] {
            for head in vector.chunks_exact_mut(HEAD) {
                let (x, y) = (head[2 * i], head[2 * i + 1]);
                head[2 * i] = c * x - s * y;
                head[2 * i + 1] = s * x + c * y;
            }
        }
    }
    for i in 0..WIDTH {
        kv[slot + i] = f32_to_f16_rn(k[i]);
        kv[slot + WIDTH + i] = f32_to_f16_rn(v[i]);
    }
    for base in (0..WIDTH).step_by(HEAD) {
        let head = &mut out[base..base + HEAD];
        head.fill(0.0);
        let mut peak = f32::NEG_INFINITY;
        let mut total = 0.0;
        for t in (pos + 1).saturating_sub(WINDOW)..=pos {
            let start = (t % SLOTS) * 2 * WIDTH + base;
            let mut score = 0.0;
            for j in 0..HEAD {
                score += q[base + j] * f16_to_f32(kv[start + j]);
            }
            score *= 0.125;
            let max = peak.max(score);
            let scale = (peak - max).exp();
            let weight = (score - max).exp();
            total = total * scale + weight;
            for j in 0..HEAD {
                head[j] = head[j] * scale + weight * f16_to_f32(kv[start + WIDTH + j]);
            }
            peak = max;
        }
        for f in head {
            *f /= total;
        }
    }
}

fn cpu_step(w: &Weights, spec: &Layout, kv: &mut [u16], pos: usize, x: &mut [f32]) -> Result<()> {
    let mut norm = [0.0; WIDTH];
    let mut q = [0.0; WIDTH];
    let mut k = [0.0; WIDTH];
    let mut v = [0.0; WIDTH];
    let mut up = [0.0; FF];
    let mut gate = [0.0; FF];
    for (layer, cache) in spec.blocks.iter().zip(kv.chunks_exact_mut(SLOTS * 2 * WIDTH)) {
        rms_norm(w.bytes(), layer.attn_norm, x, &mut norm);
        linear(w, layer.q, None, &norm, &mut q)?;
        linear(w, layer.k, None, &norm, &mut k)?;
        linear(w, layer.v, None, &norm, &mut v)?;
        attend(&mut q, &mut k, &v, cache, pos, &mut norm);
        linear(w, layer.out, None, &norm, &mut v)?;
        for i in 0..WIDTH {
            x[i] += v[i];
        }
        rms_norm(w.bytes(), layer.ffn_norm, x, &mut norm);
        linear(w, layer.gate, None, &norm, &mut gate)?;
        linear(w, layer.up, None, &norm, &mut up)?;
        for i in 0..FF {
            up[i] *= gate[i] / (1.0 + (-gate[i]).exp());
        }
        linear(w, layer.down, None, &up, &mut v)?;
        for i in 0..WIDTH {
            x[i] += v[i];
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod metal {
    use super::*;
    use makepad_ai_metal::{
        BufferStorageMode::Shared, MetalBuffer, MetalBufferBindingRef, MetalPipeline,
        MetalRuntime, MetalSize,
    };

    struct MappedWeights {
        buffer: MetalBuffer,
        _owner: Weights,
    }

    impl MappedWeights {
        fn new(rt: &MetalRuntime, weights: Weights) -> Result<Self> {
            // Kernels load F32 and F16 tensors four lanes at a time.
            for tensor in &weights.file.tensors {
                if (weights.file.data_offset + tensor.offset) % 16 != 0 {
                    return Err(format!("unaligned Talker tensor {}", tensor.name));
                }
            }
            // SAFETY: MappedRegion rounds both ends to page boundaries. The
            // immutable mapping outlives buffer, and Decoder drains the queue
            // on drop even when a command failed before normal readback.
            let buffer = unsafe { rt.create_buffer_no_copy(weights.bytes())? };
            Ok(Self { buffer, _owner: weights })
        }
    }

    pub(super) struct Decoder {
        rt: MetalRuntime,
        model: MappedWeights,
        projector: MappedWeights,
        kv: MetalBuffer,
        scratch: MetalBuffer,
        project: MetalPipeline,
        embed: MetalPipeline,
        norm: MetalPipeline,
        qkv: MetalPipeline,
        rope: MetalPipeline,
        attend: MetalPipeline,
        gate: MetalPipeline,
        residual: MetalPipeline,
        head: MetalPipeline,
    }

    impl Drop for Decoder {
        fn drop(&mut self) {
            if self.rt.command_batch_is_active() {
                let _ = self.rt.discard_command_batch();
            }
            let _ = self.rt.wait_idle();
        }
    }

    impl Decoder {
        pub(super) fn new(rt: MetalRuntime, model: Weights, projector: Weights) -> Result<Self> {
            let src = format!(
                "#define N_ROWS {PREFILL}\n#define KV_LEN {SLOTS}\n#define HISTORY {WINDOW}\n{MSL}"
            );
            let mut kernels = rt.compile_msl_pipelines(&src, &[
                "project", "embed", "norm", "qkv", "rope", "attend", "gate", "residual", "head",
            ])?;
            let mut take = |name: &str| kernels.remove(name)
                .ok_or_else(|| format!("missing Talker Metal kernel {name}"));
            Ok(Self {
                model: MappedWeights::new(&rt, model)?,
                projector: MappedWeights::new(&rt, projector)?,
                kv: rt.create_buffer(KV * 2, Shared)?,
                scratch: rt.create_buffer(PREFILL * (FF + 5 * WIDTH) * 4, Shared)?,
                project: take("project")?,
                embed: take("embed")?,
                norm: take("norm")?,
                qkv: take("qkv")?,
                rope: take("rope")?,
                attend: take("attend")?,
                gate: take("gate")?,
                residual: take("residual")?,
                head: take("head")?,
                rt,
            })
        }

        fn run(&self, pipeline: &MetalPipeline, weights: &MetalBuffer, threads: u64,
            groups: usize, tokens: usize, p: &[u32]) -> Result<()>
        {
            let mut arg = [[0u8; 4]; PREFILL + 1];
            for (dst, &x) in arg.iter_mut().zip(p) {
                *dst = x.to_ne_bytes();
            }
            self.rt.dispatch_compute(
                pipeline, arg[..p.len()].as_flattened(), &[
                    MetalBufferBindingRef { index: 1, buffer: weights, offset_bytes: 0 },
                    MetalBufferBindingRef { index: 2, buffer: &self.scratch, offset_bytes: 0 },
                    MetalBufferBindingRef { index: 3, buffer: &self.kv, offset_bytes: 0 },
                ], &[],
                MetalSize { width: groups as u64, height: tokens as u64, depth: 1 },
                MetalSize { width: threads, height: 1, depth: 1 },
            )?;
            self.rt.memory_barrier_buffers()
        }

        fn encode(&self, spec: &Layout, pos: usize, rows: &[u32], projected: usize) -> Result<()> {
            let n = rows.len();
            if projected != 0 {
                let linear = |p: &[u32]| {
                    self.run(&self.project, &self.projector.buffer, 32, WIDTH, projected, p)
                };
                linear(&[spec.linear1, spec.bias1, 0])?;
                linear(&[spec.linear2, spec.bias2, 1])?;
            }
            let run = |op: &MetalPipeline, groups, tokens, p: &[u32]| {
                self.run(op, &self.model.buffer, 32, groups, tokens, p)
            };
            let mut p = [0; PREFILL + 1];
            p[0] = projected as u32;
            p[1..=n].copy_from_slice(rows);
            run(&self.embed, 1, n, &p)?;
            for (i, b) in spec.blocks.iter().enumerate() {
                run(&self.norm, 1, n, &[b.attn_norm, 0])?;
                run(&self.qkv, WIDTH * 3, n, &[b.q, b.k, b.v])?;
                let cache = [pos as u32, i as u32];
                run(&self.rope, WIDTH / HEAD, n, &cache)?;
                self.run(&self.attend, &self.model.buffer, 256, WIDTH / HEAD, n, &cache)?;
                run(&self.residual, WIDTH, n, &[b.out, WIDTH as u32])?;
                run(&self.norm, 1, n, &[b.ffn_norm, 0])?;
                run(&self.gate, FF, n, &[b.gate, b.up])?;
                run(&self.residual, WIDTH, n, &[b.down, FF as u32])?;
            }
            run(&self.norm, 1, 1, &[spec.norm, n as u32 - 1])?;
            run(&self.head, CODES, 1, &[spec.head])
        }

        pub(super) fn forward(
            &self, spec: &Layout, pos: usize, rows: &[u32], hidden: &[f32], logits: &mut [f32],
        ) -> Result<()> {
            self.rt.begin_command_batch()?;
            let result = (|| {
                if !hidden.is_empty() {
                    self.rt.write_buffer(&self.scratch, 0, super::super::bytes(hidden))?;
                }
                self.encode(spec, pos, rows, hidden.len() / THINKER)
            })();
            if let Err(e) = result {
                let _ = self.rt.discard_command_batch();
                return Err(e);
            }
            self.rt.end_command_batch()?;
            self.rt.with_readable_buffer(&self.scratch, CODES * 4, |bytes| {
                for (out, &b) in logits.iter_mut().zip(bytes.as_chunks::<4>().0) {
                    *out = f32::from_ne_bytes(b);
                }
                Ok(())
            })
        }
    }

    const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;

// ff is also the initial 2048-wide Thinker input and the final logit
// vector. No input aliases a live result of a previous dispatch.
struct Scratch {
    float ff[N_ROWS * 3072];
    float x[N_ROWS * 768];
    float tmp[N_ROWS * 768];
    float qkv[N_ROWS * 2304];
};

#define ARGS constant uint *p [[buffer(0)]], device const uchar *w [[buffer(1)]], \
    device Scratch &s [[buffer(2)]], device half *kv [[buffer(3)]], \
    uint2 g [[threadgroup_position_in_grid]], uint lane [[thread_index_in_simdgroup]]

inline float mv(device const uchar *weights, device const float *x,
                uint n, uint row, uint lane) {
    device const half4 *a = (device const half4 *)weights + row * (n / 4);
    device const float4 *b = (device const float4 *)x;
    float sum = 0;
    for (uint i = lane; i < n / 4; i += 32)
        sum += dot(float4(a[i]), b[i]);
    return simd_sum(sum);
}

kernel void project(ARGS) {
    bool first = (p[2] == 0);
    uint n = first ? 2048 : 768;
    device float *input = first ? s.ff : s.tmp;
    device float *output = first ? s.tmp : s.qkv;
    float v = mv(w + p[0], input + g.y*n, n, g.x, lane);
    v += ((device const float *)(w + p[1]))[g.x];
    if (lane == 0) output[g.y*768 + g.x] = first ? max(0.0f, v) : v;
}

kernel void embed(ARGS) {
    device const half4 *word = (device const half4 *)(w + p[g.y+1]);
    device float4 *x = (device float4 *)(s.x + g.y*768);
    device float4 *h = (device float4 *)(s.qkv + g.y*768);
    if (g.y < p[0]) {
        float sum = 0;
        for (uint i = lane; i < 192; i += 32) sum += dot(h[i], h[i]);
        float scale = rsqrt(max(simd_sum(sum), 1e-24f));
        for (uint i = lane; i < 192; i += 32) x[i] = float4(word[i]) + scale*h[i];
    } else {
        for (uint i = lane; i < 192; i += 32) x[i] = float4(word[i]);
    }
}

kernel void norm(ARGS) {
    device const float4 *weight = (device const float4 *)(w + p[0]);
    device float4 *x = (device float4 *)(s.x + (p[1]+g.y)*768);
    device float4 *y = (device float4 *)(s.tmp + g.y*768);
    float sum = 0;
    for (uint i = lane; i < 192; i += 32) sum += dot(x[i], x[i]);
    float scale = rsqrt(simd_sum(sum) / 768.0f + 1e-6f);
    for (uint i = lane; i < 192; i += 32) y[i] = x[i] * scale * weight[i];
}

kernel void qkv(ARGS) {
    float v = mv(w + p[g.x/768], s.tmp + g.y*768, 768, g.x%768, lane);
    if (lane == 0) s.qkv[g.y*2304 + g.x] = v;
}

inline float2 rotate_pair(float2 v, float2 rot) {
    return float2(v.x*rot.x - v.y*rot.y, v.y*rot.x + v.x*rot.y);
}

kernel void rope(ARGS) {
    uint t = p[0] + g.y;
    uint j = g.x*64 + lane*2;
    uint base = (p[1]*KV_LEN + t%KV_LEN)*1536 + j;
    float phase = float(t) * exp2(-0.41524101186f * float(lane));
    float2 rot = float2(cos(phase), sin(phase));
    device float2 *q = (device float2 *)(s.qkv + g.y*2304 + j);
    q[0] = rotate_pair(q[0], rot);
    *((device half2 *)(kv+base)) = half2(rotate_pair(q[384], rot));
    *((device half2 *)(kv+base+768)) = half2(q[768]);
}

// Eight independent online softmax reductions per head. The final group
// merge rescales both numerator and denominator to the global maximum.
kernel void attend(ARGS, uint part [[simdgroup_index_in_threadgroup]]) {
    threadgroup float2 sums[8][32];
    threadgroup float2 scales[8];
    uint end = p[0] + g.y + 1;
    uint begin = end > HISTORY ? end - HISTORY : 0;
    uint j = g.x*64 + lane*2;
    float2 q = *((device float2 *)(s.qkv + g.y*2304 + j));
    float2 value = 0;
    float peak = -1e30f, total = 0;
    for (uint t = begin + part; t < end; t += 8) {
        uint base = (p[1]*KV_LEN + t%KV_LEN)*1536 + j;
        float2 k = float2(*((device half2 *)(kv+base)));
        float2 v = float2(*((device half2 *)(kv+base+768)));
        float score = simd_sum(dot(q,k)) * 0.125f;
        float next = max(peak, score);
        float scale = exp(peak - next);
        float weight = exp(score - next);
        total = total*scale + weight;
        value = value*scale + v*weight;
        peak = next;
    }
    sums[part][lane] = value;
    if (lane == 0) scales[part] = float2(peak, total);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (part != 0) return;
    for (uint i = 1; i < 8; ++i) peak = max(peak, scales[i].x);
    value = 0;
    total = 0;
    for (uint i = 0; i < 8; ++i) {
        float factor = exp(scales[i].x - peak);
        value += sums[i][lane] * factor;
        total += scales[i].y * factor;
    }
    *((device float2 *)(s.tmp + g.y*768 + j)) = value / total;
}

kernel void gate(ARGS) {
    device float *x = s.tmp + g.y*768;
    float a = mv(w + p[0], x, 768, g.x, lane);
    float b = mv(w + p[1], x, 768, g.x, lane);
    if (lane == 0) s.ff[g.y*3072 + g.x] = b * a / (1.0f + exp(-a));
}

kernel void residual(ARGS) {
    uint n = p[1];
    device float *x = n == 768 ? s.tmp : s.ff;
    float v = mv(w + p[0], x + g.y*n, n, g.x, lane);
    if (lane == 0) s.x[g.y*768 + g.x] += v;
}

kernel void head(ARGS) {
    float v = mv(w + p[0], s.tmp, 768, g.x, lane);
    if (lane == 0) s.ff[g.x] = v;
}
"#;
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{causal_hift, Flow, Token2WavPipeline, SAMPLES_PER_CODE};
    use crate::test_alloc;

    #[test]
    fn automatic_prefill_waits_for_a_full_chunk() {
        let mut talker = Talker::new(Decoder::SingleCode, Layout::default());
        for i in 1..=CHUNK {
            talker.push(42, &[0.; THINKER]).unwrap();
            assert_eq!(talker.next_code(false, false).unwrap(), (i == CHUNK).then_some(1));
        }
        assert_eq!(talker.next_code(false, false).unwrap(), None);
        assert_eq!(talker.position, CHUNK + 2);
    }

    #[test]
    fn turn_end_after_a_flushed_slot_releases_the_final_audio_once() {
        let talker = Talker::new(Decoder::SingleCode, Layout::default());
        let mut pipe = Token2WavPipeline::new(talker, Flow::miniature(), causal_hift::tests::miniature());
        let mut pcm = [0.; SAMPLES_PER_CODE];
        pipe.finish_turn();
        assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), 0);
        pipe.reset();
        pipe.push_spoken_token(42, &[0.; THINKER]).unwrap();
        pipe.flush_chunk();
        assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), SAMPLES_PER_CODE);
        assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), 0);
        pipe.finish_turn();
        assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), SAMPLES_PER_CODE);
        assert_eq!(pipe.talker.position, 6);
        assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), 0);
        assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), 0);
        assert_eq!(pipe.talker.position, 6);
    }

    #[test]
    fn flush_chunk_renders_short_audio_and_keeps_turn_history() {
        let talker = Talker::new(Decoder::SingleCode, Layout::default());
        let mut pipe = Token2WavPipeline::new(talker, Flow::miniature(), causal_hift::tests::miniature());
        let mut pcm = [0.; SAMPLES_PER_CODE];
        let hidden = [0.; THINKER];
        pipe.flush_chunk();
        assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), 0);
        let count = test_alloc::measured(|| {
            for chunk in 1..=2 {
                for id in [42, 0] {
                    pipe.push_spoken_token(id, &hidden).unwrap();
                    assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), 0);
                }
                pipe.flush_chunk();
                assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), SAMPLES_PER_CODE);
                assert!(pcm.iter().all(|v| v.is_finite()) && pcm.iter().any(|v| v.abs() > 1e-5));
                assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), 0);
                // Two text rows, AUDIO_BOS and one acoustic code, no TEXT_EOS.
                assert_eq!(pipe.talker.position, chunk * 4);
                assert_eq!(pipe.talker.pending.rows[2], row(0, AUDIO_BOS));
                assert_eq!(pipe.talker.sampler.generated, chunk);
                assert!(!pipe.codes.ended);
            }
            pipe.push_spoken_token(31, &hidden).unwrap();
            pipe.finish_turn();
            assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), SAMPLES_PER_CODE);
            assert_eq!(pipe.talker.pending.rows[1], row(0, TEXT_EOS));
            assert_eq!(pipe.read_pcm(&mut pcm).unwrap(), 0);
            assert!(pipe.codes.ended);
        });
        assert_eq!(count, 0);
        assert!(pipe.push_spoken_token(32, &hidden).is_err());
        pipe.reset();
        assert_eq!(pipe.talker.position, 0);
        pipe.push_spoken_token(32, &hidden).unwrap();
    }

    #[test]
    fn spoken_text_boundaries_and_chunk_suffix() {
        let mut p = Pending::new();
        let hidden = [1.; THINKER];
        for id in [248144, 248167, u32::MAX] {
            assert!(p.push(0, id, &hidden).is_err());
        }
        assert!(p.push(0, 0, &[0.; THINKER - 1]).is_err());
        assert!(p.push(0, 0, &[f32::NAN; THINKER]).is_err());
        assert_eq!(p.len(), 0);
        p.push(0, 248143, &hidden).unwrap();
        assert_eq!(p.prepare(0, false), 2);
        assert_eq!(&p.rows[..2], &[row(0, 248143), row(0, AUDIO_BOS)]);
        assert_eq!(p.prepare(0, true), 3);
        assert_eq!(&p.rows[..3], &[row(0, 248143), row(0, TEXT_EOS), row(0, AUDIO_BOS)]);
    }

    #[test]
    fn acoustic_eos_is_never_replayed() {
        let mut logits = vec![-1000.0; CODES];
        let mut sampler = Sampler::new();
        let mut p = Pending::new();
        let hidden = [0.; THINKER];
        let count = test_alloc::measured(|| {
            for id in 0..CHUNK {
                p.push(0, id as u32, &hidden).unwrap();
            }
            assert_eq!(p.prepare(0, true), PREFILL);
            for id in [0, 6560, ACOUSTIC_EOS] {
                logits.fill(-1000.0);
                logits[id as usize] = 1000.0;
                assert_eq!(sampler.sample(&mut logits), Ok(id));
            }
        });
        assert_eq!(count, 0);
        assert_eq!(sampler.generated, 2);
        assert_eq!(&sampler.history[..2], &[0, 6560]);
    }

    #[test]
    fn attention_wraps_and_position_zero_forgets_previous_turn() {
        let mut kv = vec![f32_to_f16_rn(1.0); SLOTS * WIDTH * 2];
        let mut q = [0.0; WIDTH];
        let mut k = [0.0; WIDTH];
        let mut out = [0.0; WIDTH];
        let pos = SLOTS + 1;
        // Uniform attention makes the exact active window observable.
        let v = [1.0 + WINDOW as f32; WIDTH];
        let count = test_alloc::measured(|| attend(&mut q, &mut k, &v, &mut kv, pos, &mut out));
        assert_eq!(count, 0);
        assert!(out.iter().all(|&x| x == 2.0));
        attend(&mut q, &mut k, &v, &mut kv, 0, &mut out);
        assert_eq!(out, v);
    }
}
