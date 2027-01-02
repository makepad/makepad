//! Streaming 25 Hz codes -> 50 Hz mel. The prompt remains read-only. Each
//! solver step and guidance branch owns its generated KV and two CNN tails.
#![forbid(unsafe_code)]

use super::{matmul, Device, Result, Weights, ACOUSTIC_EOS, FIRST_CODES, LOOKAHEAD, MEL};
use std::path::Path;

const D: usize = 512;
const HEADS: usize = 8;
const HEAD: usize = D / HEADS;
const BLOCKS: usize = 16;
const STEPS: usize = 5;
const PROMPT: usize = 302;
const ENCODERS: usize = 10;
const BASE: usize = 6;
const MAX_FRAMES: usize = FIRST_CODES * 2;
// Keep the full voice prompt and a rolling local context. At 50 Hz the
// 64-row KV rings cost 42 MiB across 160 DiT and ten Conformer histories.
const WINDOW: usize = 64;
const STREAMS: usize = STEPS * BLOCKS * 2;
const POSITIONS: usize = PROMPT + WINDOW + MAX_FRAMES;
const MAX_ROWS: usize = 2 * MAX_FRAMES;
const MOD_STRIDE: usize = 9 * D;

// All addresses below count f32 elements. Keep both implementations on
// the same layout so no stage needs a host readback or a reshape allocation.
const SLOT: usize = MAX_ROWS * D;
const X: usize = 0;
const A: usize = X + SLOT;
const B: usize = A + SLOT;
const Q: usize = B + SLOT;
const K: usize = Q + SLOT;
const V: usize = K + SLOT;
const MIX: usize = V + SLOT;
const EXPAND: usize = MIX + SLOT;
const MU: usize = EXPAND + 5 * SLOT;
const Y: usize = MU + MAX_FRAMES * MEL;
const CNN: usize = Y + MAX_FRAMES * MEL;
const KV: usize = CNN + (6 + STREAMS * 4) * D;
const SCRATCH: usize = KV + (ENCODERS + STREAMS) * WINDOW * 2 * D;
const _: () = assert!(SCRATCH * 4 <= 48 * 1024 * 1024);

fn validate_cache(att: &[u64], cnn: &[u64]) -> Result<()> {
    if att != [128, PROMPT as u64, (STEPS * BLOCKS * HEADS) as u64, 2]
        || cnn != [1024, 2, (STEPS * BLOCKS) as u64, 2]
    {
        return Err(format!("prompt_cache.gguf requires a 5-step DiT cache (attention [128, 302, 640, 2], convolution [1024, 2, 80, 2]), got {att:?} and {cnn:?}"));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Linear {
    weight: usize,
    bias: usize,
    input: usize,
    output: usize,
}

#[derive(Clone, Copy)]
struct Norm {
    scale: usize,
    bias: usize,
}

#[derive(Clone, Copy)]
struct Attention {
    q: Linear,
    k: Linear,
    v: Linear,
    out: Linear,
}

struct Encoder {
    att: Attention,
    u: usize,
    v: usize,
    pos: usize,
    mha: Norm,
    ff: Norm,
    up: Linear,
    down: Linear,
}

struct Block {
    att: Attention,
    q_norm: Norm,
    k_norm: Norm,
    conv: [Linear; 2],
    norm: Norm,
    up: Linear,
    down: Linear,
    modulation: usize,
}

struct Model {
    zero: usize,
    input: usize,
    speaker: usize,
    prompt: usize,
    voice: usize,
    tails: usize,
    embed: [Linear; 2],
    norm: [Norm; 2],
    pre: [Linear; 2],
    repeat: Linear,
    layers: Vec<Encoder>,
    after: Norm,
    project: Linear,
    in_proj: Linear,
    blocks: Vec<Block>,
    final_mod: usize,
    final_proj: Linear,
}

// Precompute the five time-dependent adaLN tables and the relative
// position projections. Neither depends on the utterance.
struct Pack(Vec<f32>);

impl Pack {
    fn append(&mut self, data: &[f32]) -> usize {
        let start = self.0.len();
        self.0.extend_from_slice(data);
        start
    }

    fn linear(&mut self, w: &Weights, name: &str, input: usize, output: usize) -> Result<Linear> {
        Ok(Linear {
            weight: self.append(w.f32(&format!("{name}.weight"), &[input, output])?),
            bias: self.append(w.f32(&format!("{name}.bias"), &[output])?),
            input, output,
        })
    }

    fn norm(&mut self, w: &Weights, name: &str, width: usize) -> Result<Norm> {
        Ok(Norm {
            scale: self.append(w.f32(&format!("{name}.weight"), &[width])?),
            bias: self.append(w.f32(&format!("{name}.bias"), &[width])?),
        })
    }

    fn conv(&mut self, w: &Weights, name: &str, taps: usize) -> Result<Linear> {
        let src = w.f32(&format!("{name}.weight"), &[taps, D, D])?;
        let weight = self.0.len();
        for row in src.chunks_exact(D * taps) {
            for t in 0..taps {
                self.0.extend(row[t..].iter().step_by(taps).copied());
            }
        }
        let bias = self.append(w.f32(&format!("{name}.bias"), &[D])?);
        Ok(Linear { weight, bias, input: taps * D, output: D })
    }

    fn encoder(&mut self, w: &Weights, i: usize, pos: &[f32]) -> Result<Encoder> {
        let p = if i < BASE { format!("encoders.{i}") } else { format!("up_encoders.{}", i - BASE) };
        let a = format!("{p}.self_attn");
        let projected = self.0.len();
        self.0.resize(projected + pos.len(), 0.);
        matmul(pos, w.f32(&format!("{a}.linear_pos.weight"), &[D, D])?,
            &mut self.0[projected..], POSITIONS, D, D)?;
        let mut att = |key| self.linear(w, &format!("{a}.linear_{key}"), D, D);
        Ok(Encoder {
            att: Attention { q: att("q")?, k: att("k")?, v: att("v")?, out: att("out")? },
            u: self.append(w.f32(&format!("{a}.pos_bias_u"), &[HEAD, HEADS])?),
            v: self.append(w.f32(&format!("{a}.pos_bias_v"), &[HEAD, HEADS])?),
            pos: projected,
            mha: self.norm(w, &format!("{p}.norm_mha"), D)?,
            ff: self.norm(w, &format!("{p}.norm_ff"), D)?,
            up: self.linear(w, &format!("{p}.feed_forward.w_1"), D, 4 * D)?,
            down: self.linear(w, &format!("{p}.feed_forward.w_2"), 4 * D, D)?,
        })
    }

    fn modulation(&mut self, w: &Weights, p: &str, time: &[f32], size: usize) -> Result<usize> {
        let a = format!("{p}.adaLN_modulation.1");
        let start = self.0.len();
        self.0.resize(start + STEPS * size, 0.);
        project(time, w, &a, D, size, &mut self.0[start..])?;
        Ok(start)
    }

    fn block(&mut self, w: &Weights, i: usize, time: &[f32]) -> Result<Block> {
        let p = format!("estimator.blocks.{i}");
        let mut att = |key| self.linear(w, &format!("{p}.attn.{key}"), D, D);
        Ok(Block {
            att: Attention { q: att("to_q")?, k: att("to_k")?, v: att("to_v")?, out: att("proj")? },
            q_norm: self.norm(w, &format!("{p}.attn.q_norm"), HEAD)?,
            k_norm: self.norm(w, &format!("{p}.attn.k_norm"), HEAD)?,
            conv: [
                self.conv(w, &format!("{p}.conv.block.1"), 3)?,
                self.conv(w, &format!("{p}.conv.block.6"), 3)?,
            ],
            norm: self.norm(w, &format!("{p}.conv.block.3"), D)?,
            up: self.linear(w, &format!("{p}.mlp.fc1"), D, D * 4)?,
            down: self.linear(w, &format!("{p}.mlp.fc2"), D * 4, D)?,
            modulation: self.modulation(w, &p, time, MOD_STRIDE)?,
        })
    }
}

fn project(x: &[f32], w: &Weights, name: &str, input: usize, output: usize, y: &mut [f32]) -> Result<()> {
    let weights = w.f32(&format!("{name}.weight"), &[input, output])?;
    let bias = w.f32(&format!("{name}.bias"), &[output])?;
    matmul(x, weights, y, x.len() / input, input, output)?;
    for row in y.chunks_exact_mut(output) {
        for (v, &b) in row.iter_mut().zip(bias) {
            *v += b;
        }
    }
    Ok(())
}

fn time(step: usize) -> f32 {
    1. - (std::f32::consts::FRAC_PI_2 * step as f32 / STEPS as f32).cos()
}

fn time_table(w: &Weights) -> Result<Vec<f32>> {
    let mut sinusoid = [0.; STEPS * 256];
    for (s, row) in sinusoid.chunks_exact_mut(256).enumerate() {
        for j in 0..128 {
            let theta = 1000. * time(s) * 10000f32.powf(-(j as f32) / 128.);
            (row[128 + j], row[j]) = theta.sin_cos();
        }
    }
    let mut a = vec![0.; STEPS * D];
    let mut b = vec![0.; STEPS * D];
    project(&sinusoid, w, "estimator.t_embedder.mlp.0", 256, D, &mut a)?;
    for v in &mut a { *v /= 1. + (-*v).exp(); }
    project(&a, w, "estimator.t_embedder.mlp.2", D, D, &mut b)?;
    for v in &mut b { *v /= 1. + (-*v).exp(); }
    Ok(b)
}

impl Model {
    fn load(root: &Path) -> Result<(Self, Vec<f32>)> {
        let c = Weights::open(&root.join(super::PROMPT), "t2w_prompt_cache")?;
        let att = "prompt_cache.estimator_att_cache";
        let cnn = "prompt_cache.estimator_cnn_cache";
        validate_cache(
            &c.file.require_tensor(att).map_err(|e| e.to_string())?.dimensions,
            &c.file.require_tensor(cnn).map_err(|e| e.to_string())?.dimensions,
        )?;
        let enc = Weights::open(&root.join(super::ENCODER), "upsample_encoder_v2")?;
        let dit = Weights::open(&root.join(super::DIT), "flow_matching")?;
        let extra = Weights::open(&root.join(super::EXTRA), "flow_extra")?;
        let mut pack = Pack(Vec::with_capacity((c.file.file_size + enc.file.file_size
            + dit.file.file_size + extra.file.file_size) as usize / 4));
        let prompt = pack.append(c.f32("prompt_cache.conformer_att_cache", &[128, PROMPT, HEADS, ENCODERS])?);
        let voice = pack.append(c.f32(att, &[128, PROMPT, STEPS * BLOCKS * HEADS, 2])?);
        let tails = pack.append(c.f32("prompt_cache.conformer_cnn_cache", &[D, 6, 1])?);
        let cached = c.f32(cnn, &[D * 2, 2, STEPS * BLOCKS, 2])?;
        for layer in cached.chunks_exact(D * 4) {
            for half in [0, D] {
                pack.append(&layer[half..half + D]);
                pack.append(&layer[half + D * 2..half + D * 3]);
            }
        }
        let mut spk = [0.; 192];
        spk.copy_from_slice(c.f32("prompt_cache.spk_cb", &[192, 1])?);
        let length = spk.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-12);
        for v in &mut spk { *v /= length; }
        let mut speaker = [0.; MEL];
        project(&spk, &extra, "spk_embed_affine_layer", 192, MEL, &mut speaker)?;
        let speaker = pack.append(&speaker);
        let mut pos = vec![0.; POSITIONS * D];
        for (i, row) in pos.chunks_exact_mut(D).enumerate() {
            for j in 0..D / 2 {
                let theta = (i as f32 - MAX_FRAMES as f32) * 10000f32.powf(-(j as f32) / 256.);
                (row[j * 2], row[j * 2 + 1]) = theta.sin_cos();
            }
        }
        let layers = (0..ENCODERS).map(|i| pack.encoder(&enc, i, &pos)).collect::<Result<_>>()?;
        let t = time_table(&dit)?;
        let blocks = (0..BLOCKS).map(|i| pack.block(&dit, i, &t)).collect::<Result<_>>()?;
        let model = Self {
            zero: pack.append(&[0.; LOOKAHEAD * D]),
            input: pack.append(extra.f32("input_embedding.weight", &[D, ACOUSTIC_EOS as usize])?),
            speaker, prompt, voice, tails, layers, blocks,
            embed: [pack.linear(&enc, "embed.out.0", D, D)?, pack.linear(&enc, "up_embed.out.0", D, D)?],
            norm: [pack.norm(&enc, "embed.out.1", D)?, pack.norm(&enc, "up_embed.out.1", D)?],
            pre: [
                pack.conv(&enc, "pre_lookahead_layer.conv1", 4)?,
                pack.conv(&enc, "pre_lookahead_layer.conv2", 3)?,
            ],
            repeat: pack.conv(&enc, "up_layer.conv", 5)?,
            after: pack.norm(&enc, "after_norm", D)?,
            project: pack.linear(&extra, "encoder_proj", D, MEL)?,
            in_proj: pack.linear(&dit, "estimator.in_proj", 4 * MEL, D)?,
            final_mod: pack.modulation(&dit, "estimator.final_layer", &t, D * 2)?,
            final_proj: pack.linear(&dit, "estimator.final_layer.linear", D, MEL)?,
        };
        Ok((model, pack.0))
    }
}

#[derive(Clone, Copy)]
#[repr(u32)]
enum Act { Identity, Leaky, Silu, Gelu, Mish, Embed }

impl Act {
    fn apply(self, x: f32) -> f32 {
        match self {
            Self::Identity => x,
            Self::Leaky => x.max(x * 0.01),
            Self::Silu => x / (1. + (-x).exp()),
            Self::Gelu => x * 0.5 * (1. + (0.79788456 * x * (1. + 0.044715 * x * x)).tanh()),
            Self::Mish => x * x.exp().ln_1p().tanh(),
            Self::Embed => x * (D as f32).sqrt(),
        }
    }
}

struct Engine {
    data: Vec<f32>,
    state: Vec<f32>,
    #[cfg(target_os = "macos")]
    gpu: Option<metal::Kernels>,
}

#[derive(Clone, Copy)]
struct History {
    slot: usize,
    prompt: usize,
    length: usize,
    previous: usize,
}

const _: () = assert!(std::mem::size_of::<History>() <= 32 && !std::mem::needs_drop::<History>());

impl Engine {
    fn new(data: Vec<f32>, device: &Device) -> Result<Self> {
        match device {
            #[cfg(target_os = "macos")]
            Device::Metal(rt) => {
                let gpu = metal::Kernels::new(rt.clone(), &data, SCRATCH)?;
                Ok(Self { data: Vec::new(), state: Vec::new(), gpu: Some(gpu) })
            }
            Device::Cpu => Ok(Self {
                state: vec![0.; SCRATCH], data,
                #[cfg(target_os = "macos")]
                gpu: None,
            }),
        }
    }

    fn linear(&mut self, l: Linear, src: usize, dst: usize, n: usize, act: Act) -> Result<()> {
        #[cfg(target_os = "macos")]
        if let Some(gpu) = &self.gpu {
            return gpu.run(&gpu.linear, &[src, dst, l.weight, l.bias, n, l.input, l.output, act as usize],
                l.output / 8, n.div_ceil(8), 128);
        }
        let (x, y) = if src < dst {
            let (a, b) = self.state.split_at_mut(dst);
            (&a[src..], &mut b[..n * l.output])
        } else {
            let (a, b) = self.state.split_at_mut(src);
            (&b[..], &mut a[dst..dst + n * l.output])
        };
        matmul(x, &self.data[l.weight..], y, n, l.input, l.output)?;
        for row in y.chunks_exact_mut(l.output) {
            for (x, &b) in row.iter_mut().zip(&self.data[l.bias..]) {
                *x = act.apply(*x + b);
            }
        }
        Ok(())
    }

    fn norm(&mut self, src: usize, dst: usize, n: usize, width: usize, norm: Norm,
        adaptive: bool, act: Act) -> Result<()> {
        #[cfg(target_os = "macos")]
        if let Some(gpu) = &self.gpu {
            return gpu.run(&gpu.normalize, &[src, dst, norm.scale, norm.bias, width, adaptive as usize,
                act as usize], n, 1, 32);
        }
        for r in 0..n {
            let start = src + r * width;
            let row = &self.state[start..start + width];
            let mean = row.iter().sum::<f32>() / width as f32;
            let var = row.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / width as f32;
            let inv = (var + if adaptive { 1e-6 } else { 1e-5 }).sqrt().recip();
            for j in 0..width {
                let v = (self.state[start + j] - mean) * inv;
                let scale = self.data[norm.scale + j] + if adaptive { 1. } else { 0. };
                self.state[dst + r * width + j] = act.apply(v * scale + self.data[norm.bias + j]);
            }
        }
        Ok(())
    }

    fn modulate(&mut self, offset: usize, n: usize) -> Result<()> {
        self.norm(X, A, n, D, Norm { scale: offset + D, bias: offset }, true, Act::Identity)
    }

    fn residual(&mut self, src: usize, dst: usize, n: usize, gate: usize) -> Result<()> {
        #[cfg(target_os = "macos")]
        if let Some(gpu) = &self.gpu {
            return gpu.run(&gpu.residual, &[src, dst, gate], n * D / 128, 1, 128);
        }
        for i in 0..n * D {
            let gain = if gate == 0 { 1. } else { self.data[gate + i % D] };
            self.state[dst + i] += self.state[src + i] * gain;
        }
        Ok(())
    }

    fn copy(&mut self, from_weights: bool, src: usize, dst: usize, count: usize) -> Result<()> {
        #[cfg(target_os = "macos")]
        if let Some(gpu) = &self.gpu {
            return gpu.run(&gpu.transfer, &[src, dst, from_weights as usize, count], count.div_ceil(128), 1, 128);
        }
        if from_weights {
            self.state[dst..dst + count].copy_from_slice(&self.data[src..src + count]);
        } else {
            self.state.copy_within(src..src + count, dst);
        }
        Ok(())
    }

    // Build contiguous causal windows in tap-major order. The convolution
    // history always stores its input, before activation or residual addition.
    fn conv(&mut self, l: Linear, src: usize, dst: usize, rows: usize, history: usize,
        repeat: usize, act: Act) -> Result<()> {
        let taps = l.input / D;
        // Only the estimator has two classifier-free guidance branches.
        let batch = if history >= CNN + 6 * D { 2 } else { 1 };
        let n = rows / batch;
        let past = if history == 0 { 0 } else { taps - 1 };
        let size = rows * l.input;
        #[cfg(target_os = "macos")]
        let gpu = self.gpu.as_ref();
        #[cfg(not(target_os = "macos"))]
        let gpu: Option<()> = None;
        #[cfg(target_os = "macos")]
        if let Some(gpu) = gpu {
            gpu.run(&gpu.windows, &[src, EXPAND, taps, n, history, past, repeat], size / 128, 1, 128)?;
        }
        if gpu.is_none() {
            for i in 0..size / D {
                let b = i / (taps * n);
                let t = i / taps % n + i % taps;
                let at = if t < past { history + (b * STEPS * BLOCKS * 4 + t) * D }
                    else { src + (b * n + t - past) / repeat * D };
                self.state.copy_within(at..at + D, EXPAND + i * D);
            }
        }
        if past != 0 {
            for b in 0..batch {
                let offset = history + b * STEPS * BLOCKS * 4 * D;
                self.copy(false, EXPAND + ((b + 1) * n * taps - past) * D, offset, past * D)?;
            }
        }
        self.linear(l, EXPAND, dst, rows, act)
    }

    fn attend(&mut self, h: History, rows: usize, base: usize, enc: Option<&Encoder>) -> Result<()> {
        let (q_src, k_src, v_src, dst) = (Q + base, K + base, V + base, MIX + base);
        let start = h.previous % WINDOW;
        let recent = h.previous.min(WINDOW - rows);
        let ring = KV + h.slot * WINDOW * 2 * D;
        #[cfg(target_os = "macos")]
        if let Some(gpu) = &self.gpu {
            let (u, v, pos) = enc.map_or((0, 0, 0), |l| (l.u, l.v, l.pos));
            gpu.run(&gpu.save_kv, &[k_src, v_src, ring, start], rows * D / 128, 1, 128)?;
            return gpu.run(&gpu.attention, &[q_src, dst, ring, h.prompt, h.length, start, recent, rows,
                u, v, pos], HEADS, rows, 256);
        }
        for t in 0..rows {
            let a = ring + (start + t) % WINDOW * D * 2;
            self.state.copy_within(k_src + t * D..k_src + (t + 1) * D, a);
            self.state.copy_within(v_src + t * D..v_src + (t + 1) * D, a + D);
        }
        let mut logits = [0.; PROMPT + WINDOW];
        let count = h.length + recent + rows;
        for t in 0..rows {
            for head in 0..HEADS {
                let j = head * HEAD;
                let row = t * D + j;
                let mut max = f32::NEG_INFINITY;
                for (i, score) in logits[..count].iter_mut().enumerate() {
                    let keys = if i < h.length {
                        &self.data[h.prompt + (head * PROMPT + i) * HEAD * 2..]
                    } else {
                        let slot = (WINDOW + start - recent + i - h.length) % WINDOW;
                        &self.state[ring + slot * D * 2 + j..]
                    };
                    let mut dot = 0.;
                    for d in 0..HEAD {
                        let q = self.state[q_src + row + d];
                        if let Some(l) = enc {
                            let p = MAX_FRAMES + h.length + recent + t - i;
                            dot += (q + self.data[l.u + j + d]) * keys[d]
                                + (q + self.data[l.v + j + d]) * self.data[l.pos + p * D + j + d];
                        } else {
                            dot += q * keys[d];
                        }
                    }
                    *score = dot * 0.125;
                    max = max.max(*score);
                }
                let mut total = 0.;
                let mut output = [0.; HEAD];
                for (i, value) in logits[..count].iter().enumerate() {
                    let weight = (value - max).exp();
                    total += weight;
                    let values = if i < h.length {
                        &self.data[h.prompt + (head * PROMPT + i) * HEAD * 2 + HEAD..]
                    } else {
                        let slot = (WINDOW + start - recent + i - h.length) % WINDOW;
                        &self.state[ring + slot * D * 2 + D + j..]
                    };
                    for d in 0..HEAD { output[d] += weight * values[d]; }
                }
                for d in 0..HEAD { self.state[dst + row + d] = output[d] / total; }
            }
        }
        Ok(())
    }


    fn prepare(&mut self, n: usize, speaker: usize) -> Result<()> {
        #[cfg(target_os = "macos")]
        if let Some(gpu) = &self.gpu {
            return gpu.run(&gpu.condition, &[A, MU, Y, speaker, n], 2 * n, 1, MEL);
        }
        for r in 0..2 * n {
            let at = A + r * MEL * 4;
            let src = r % n * MEL;
            self.state.copy_within(Y + src..Y + src + MEL, at);
            self.state[at + MEL..at + 4 * MEL].fill(0.);
            if r < n {
                self.state.copy_within(MU + src..MU + src + MEL, at + MEL);
                self.state[at + MEL * 2..at + MEL * 3].copy_from_slice(&self.data[speaker..speaker + MEL]);
            }
        }
        Ok(())
    }

    fn euler(&mut self, n: usize, dt: f32) -> Result<()> {
        #[cfg(target_os = "macos")]
        if let Some(gpu) = &self.gpu {
            return gpu.run(&gpu.euler, &[B, Y, n * MEL, dt.to_bits() as usize], n, 1, MEL);
        }
        for i in 0..n * MEL {
            self.state[Y + i] += dt * (1.7 * self.state[B + i] - 0.7 * self.state[B + n * MEL + i]);
        }
        Ok(())
    }

    fn qkv(&mut self, att: Attention, n: usize) -> Result<()> {
        self.linear(att.q, A, Q, n, Act::Identity)?;
        self.linear(att.k, A, K, n, Act::Identity)?;
        self.linear(att.v, A, V, n, Act::Identity)
    }

    fn encode(&mut self, m: &Model, codes: &[u32], count: usize, previous: usize) -> Result<()> {
        let span = count + LOOKAHEAD;
        for (i, &id) in codes.iter().enumerate() {
            self.copy(true, m.input + id as usize * D, A + i * D, D)?;
        }
        self.linear(m.embed[0], A, B, codes.len(), Act::Identity)?;
        self.norm(B, X, codes.len(), D, m.norm[0], false, Act::Embed)?;
        if codes.len() < span {
            self.copy(true, m.zero, X + codes.len() * D, (span - codes.len()) * D)?;
        }
        self.conv(m.pre[0], X, A, count, 0, 1, Act::Leaky)?;
        self.conv(m.pre[1], A, B, count, CNN, 1, Act::Identity)?;
        self.residual(B, X, count, 0)?;
        for (i, layer) in m.layers.iter().enumerate() {
            let rate = if i < BASE { 1 } else { 2 };
            let n = rate * count;
            if i == BASE {
                self.conv(m.repeat, X, A, n, CNN + D * 2, 2, Act::Identity)?;
                self.linear(m.embed[1], A, B, n, Act::Identity)?;
                self.norm(B, X, n, D, m.norm[1], false, Act::Embed)?;
            }
            self.norm(X, A, n, D, layer.mha, false, Act::Identity)?;
            self.qkv(layer.att, n)?;
            self.attend(History {
                slot: i, prompt: m.prompt + i * PROMPT * D * 2,
                length: PROMPT / 2 * rate, previous: previous * rate,
            }, n, 0, Some(layer))?;
            self.linear(layer.att.out, MIX, B, n, Act::Identity)?;
            self.residual(B, X, n, 0)?;
            self.norm(X, A, n, D, layer.ff, false, Act::Identity)?;
            self.linear(layer.up, A, EXPAND, n, Act::Silu)?;
            self.linear(layer.down, EXPAND, B, n, Act::Identity)?;
            self.residual(B, X, n, 0)?;
        }
        self.norm(X, A, count * 2, D, m.after, false, Act::Identity)?;
        self.linear(m.project, A, MU, count * 2, Act::Identity)
    }

    fn estimate(&mut self, m: &Model, step: usize, n: usize, previous: usize) -> Result<()> {
        let rows = n * 2;
        self.prepare(n, m.speaker)?;
        self.linear(m.in_proj, A, X, rows, Act::Identity)?;
        for (i, block) in m.blocks.iter().enumerate() {
            let layer = step * BLOCKS + i;
            let att = block.modulation + step * MOD_STRIDE;
            let ff = att + 3 * D;
            let conv = ff + 3 * D;
            self.modulate(att, rows)?;
            self.qkv(block.att, rows)?;
            self.norm(Q, Q, rows * HEADS, HEAD, block.q_norm, false, Act::Identity)?;
            self.norm(K, K, rows * HEADS, HEAD, block.k_norm, false, Act::Identity)?;
            for branch in 0..2 {
                let index = branch * STEPS * BLOCKS + layer;
                self.attend(History {
                    slot: ENCODERS + index, prompt: m.voice + index * PROMPT * D * 2,
                    length: PROMPT, previous,
                }, n, branch * n * D, None)?;
            }
            self.linear(block.att.out, MIX, B, rows, Act::Identity)?;
            self.residual(B, X, rows, att + D * 2)?;
            self.modulate(conv, rows)?;
            let history = CNN + (6 + layer * 4) * D;
            self.conv(block.conv[0], A, B, rows, history, 1, Act::Identity)?;
            self.norm(B, A, rows, D, block.norm, false, Act::Mish)?;
            self.conv(block.conv[1], A, B, rows, history + 2 * D, 1, Act::Identity)?;
            self.residual(B, X, rows, conv + D * 2)?;
            self.modulate(ff, rows)?;
            self.linear(block.up, A, EXPAND, rows, Act::Gelu)?;
            self.linear(block.down, EXPAND, B, rows, Act::Identity)?;
            self.residual(B, X, rows, ff + D * 2)?;
        }
        self.modulate(m.final_mod + step * 2 * D, rows)?;
        self.linear(m.final_proj, A, B, rows, Act::Identity)?;
        self.euler(n, time(step + 1) - time(step))
    }

    fn run(&mut self, m: &Model, codes: &[u32], n: usize, past: usize, mel: &mut [f32]) -> Result<()> {
        #[cfg(target_os = "macos")]
        if let Some(gpu) = &self.gpu {
            gpu.start(Y, mel)?;
        } else {
            self.state[Y..Y + mel.len()].copy_from_slice(mel);
        }
        #[cfg(not(target_os = "macos"))]
        self.state[Y..Y + mel.len()].copy_from_slice(mel);
        if past == 0 {
            self.copy(true, m.tails, CNN, KV - CNN)?;
        }
        self.encode(m, codes, n, past)?;
        for step in 0..STEPS {
            self.estimate(m, step, n * 2, past * 2)?;
        }
        #[cfg(target_os = "macos")]
        if let Some(gpu) = &self.gpu {
            return gpu.finish(Y, mel);
        }
        mel.copy_from_slice(&self.state[Y..Y + mel.len()]);
        Ok(())
    }
}

const SEED: u32 = 0xffc14315;

pub(super) struct Flow {
    model: Model,
    engine: Engine,
    past: usize,
    seed: u32,
}

impl Flow {
    // Zero projections and no attention layers leave the seeded noise in
    // place. Exercise real packet dimensions and the solver without GGUFs.
    #[cfg(test)]
    pub(super) fn miniature() -> Self {
        let linear = |input, output| Linear { weight: 0, bias: 0, input, output };
        let square = linear(D, D);
        let norm = Norm { scale: 0, bias: 0 };
        let model = Model {
            zero: 0, input: 0, speaker: 0, prompt: 0, voice: 0, tails: 0,
            embed: [square; 2], norm: [norm; 2], pre: [square; 2], repeat: square,
            layers: Vec::new(), after: norm, project: linear(D, MEL),
            in_proj: linear(MEL * 4, D), blocks: Vec::new(), final_mod: 0,
            final_proj: linear(D, MEL),
        };
        let engine = Engine {
            data: vec![0.; KV - CNN], state: vec![0.; KV],
            #[cfg(target_os = "macos")]
            gpu: None,
        };
        Self { model, engine, past: 0, seed: SEED }
    }

    pub(super) fn load(root: &Path, device: &Device) -> Result<Self> {
        let (model, data) = Model::load(root)?;
        Ok(Self { model, engine: Engine::new(data, device)?, past: 0, seed: SEED })
    }

    pub(super) fn reset(&mut self) {
        self.seed = SEED;
        self.past = 0;
    }

    pub(super) fn decode(&mut self, codes: &[u32], n: usize, mel: &mut [f32]) -> Result<()> {
        if !(1..=FIRST_CODES).contains(&n) || !(n..=n + LOOKAHEAD).contains(&codes.len())
            || mel.len() != n * MEL * 2 || codes.iter().any(|&id| id >= ACOUSTIC_EOS)
        {
            return Err("invalid Token2Wav acoustic input span".into());
        }
        for pair in mel.chunks_exact_mut(2) {
            let mut uniform = || {
                self.seed ^= self.seed << 13;
                self.seed ^= self.seed >> 17;
                self.seed ^= self.seed << 5;
                self.seed as f32 * (1. / 4294967296.)
            };
            let r = (-2. * uniform().ln()).sqrt();
            let (a, b) = (std::f32::consts::TAU * uniform()).sin_cos();
            pair[0] = r * a;
            pair[1] = r * b;
        }
        let result = self.engine.run(&self.model, codes, n, self.past, mel);
        #[cfg(target_os = "macos")]
        if result.is_err() {
            if let Some(gpu) = &self.engine.gpu { gpu.abort(); }
        }
        result?;
        if !mel.iter().all(|v| v.is_finite()) {
            return Err("non-finite DiT output".into());
        }
        self.past += n;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod metal {
    use super::super::bytes;
    use super::*;
    use makepad_ai_metal::{
        BufferStorageMode::Shared, MetalBuffer, MetalBufferBindingRef, MetalPipeline,
        MetalRuntime, MetalSize,
    };

    pub(super) struct Kernels {
        runtime: MetalRuntime,
        weights: MetalBuffer,
        state: MetalBuffer,
        pub(super) linear: MetalPipeline,
        pub(super) normalize: MetalPipeline,
        pub(super) residual: MetalPipeline,
        pub(super) transfer: MetalPipeline,
        pub(super) windows: MetalPipeline,
        pub(super) save_kv: MetalPipeline,
        pub(super) attention: MetalPipeline,
        pub(super) condition: MetalPipeline,
        pub(super) euler: MetalPipeline,
    }

    impl Kernels {
        pub(super) fn new(runtime: MetalRuntime, data: &[f32], size: usize) -> Result<Self> {
            let weights = runtime.create_buffer_with_bytes(bytes(data), Shared)?;
            let state = runtime.create_buffer(size * 4, Shared)?;
            let source = format!("#define D {D}u\n#define WINDOW {WINDOW}u\n#define PROMPT {PROMPT}u\n#define MAX_FRAMES {MAX_FRAMES}u\n#define BANK {}u\n{SOURCE}", STEPS * BLOCKS * 4);
            let mut programs = runtime.compile_msl_pipelines(&source, &[
                "linear", "normalize", "residual", "transfer", "windows", "save_kv", "attention",
                "condition", "euler",
            ])?;
            let mut take = |name: &str| programs.remove(name)
                .ok_or_else(|| format!("missing Token2Wav Metal kernel {name}"));
            Ok(Self {
                runtime, weights, state,
                linear: take("linear")?,
                normalize: take("normalize")?,
                residual: take("residual")?,
                transfer: take("transfer")?,
                windows: take("windows")?,
                save_kv: take("save_kv")?,
                attention: take("attention")?,
                condition: take("condition")?,
                euler: take("euler")?,
            })
        }

        pub(super) fn start(&self, at: usize, noise: &[f32]) -> Result<()> {
            self.runtime.begin_command_batch()?;
            self.runtime.write_buffer(&self.state, at * 4, bytes(noise))
        }

        pub(super) fn run(&self, pipeline: &MetalPipeline, params: &[usize], width: usize, height: usize, threads: usize) -> Result<()> {
            let mut words = [[0u8; 4]; 12];
            for (dst, &src) in words.iter_mut().zip(params) { *dst = (src as u32).to_ne_bytes(); }
            let args = words[..params.len()].as_flattened();
            self.runtime.dispatch_compute(pipeline, args, &[
                MetalBufferBindingRef { index: 1, buffer: &self.weights, offset_bytes: 0 },
                MetalBufferBindingRef { index: 2, buffer: &self.state, offset_bytes: 0 },
            ], &[], MetalSize { width: width as u64, height: height as u64, depth: 1 },
                MetalSize { width: threads as u64, height: 1, depth: 1 })?;
            self.runtime.memory_barrier_buffers()
        }

        pub(super) fn finish(&self, at: usize, mel: &mut [f32]) -> Result<()> {
            self.runtime.end_command_batch()?;
            self.runtime.with_readable_buffer_range(&self.state, at * 4, mel.len() * 4, |data| {
                for (v, bytes) in mel.iter_mut().zip(data.chunks_exact(4)) {
                    *v = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                }
                Ok(())
            })
        }

        pub(super) fn abort(&self) {
            let _ = self.runtime.discard_command_batch();
        }
    }

    const SOURCE: &str = r#"
#include <metal_stdlib>
#include <metal_simdgroup_matrix>
using namespace metal;
#define BUFFERS constant uint *p [[buffer(0)]], device const float *w [[buffer(1)]], device float *x [[buffer(2)]]

inline float activate(float a, uint kind) {
    switch (kind) {
        case 1: return max(a, 0.01f * a);
        case 2: return a / (1.f + exp(-a));
        case 3: return a * 0.5f * (1.f + tanh(0.79788456f * a * (1.f + 0.044715f * a * a)));
        case 4: return a * tanh(log(1.f + exp(a)));
        case 5: return a * sqrt(512.f);
        default: return a;
    }
}

// Four SIMD groups split each dot product along the input axis. All input
// slots have enough room for eight rows, even in a short last packet.
kernel void linear(BUFFERS, uint2 g [[threadgroup_position_in_grid]], uint tid [[thread_index_in_threadgroup]],
                   uint sg [[simdgroup_index_in_threadgroup]]) {
    uint m = g.y * 8, j = g.x * 8;
    uint k = p[5], n = p[6];
    simdgroup_float8x8 sum = make_filled_simdgroup_matrix<float, 8>(0.f);
    for (uint i = sg * 8; i < k; i += 32) {
        simdgroup_float8x8 a, b;
        simdgroup_load(a, x + p[0] + m * k + i, k);
        simdgroup_load(b, w + p[2] + j * k + i, k, 0, true);
        simdgroup_multiply_accumulate(sum, a, b, sum);
    }
    threadgroup float tile[256];
    simdgroup_store(sum, tile + sg * 64, 8);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (tid < 64) {
        uint r = m + tid / 8, col = j + tid % 8;
        float v = (tile[tid] + tile[64 + tid]) + (tile[128 + tid] + tile[192 + tid]);
        if (r < p[4]) x[p[1] + r * n + col] = activate(v + w[p[3] + col], p[7]);
    }
}

kernel void normalize(BUFFERS, uint row [[threadgroup_position_in_grid]], uint lane [[thread_index_in_simdgroup]]) {
    uint width = p[4];
    device float *a = x + p[0] + row * width;
    float sum = 0.f;
    for (uint i = lane; i < width; i += 32) sum += a[i];
    float mean = simd_sum(sum) / float(width);
    float ss = 0.f;
    for (uint i = lane; i < width; i += 32) {
        float v = a[i] - mean;
        ss += v * v;
    }
    float inv = rsqrt(simd_sum(ss) / float(width) + (p[5] ? 1e-6f : 1e-5f));
    for (uint i = lane; i < width; i += 32) {
        float v = (a[i] - mean) * inv * (w[p[2] + i] + float(p[5])) + w[p[3] + i];
        x[p[1] + row * width + i] = activate(v, p[6]);
    }
}

kernel void residual(BUFFERS, uint i [[thread_position_in_grid]]) {
    x[p[1] + i] += x[p[0] + i] * (p[2] ? w[p[2] + i % D] : 1.f);
}

kernel void transfer(BUFFERS, uint i [[thread_position_in_grid]]) {
    if (i < p[3]) x[p[1] + i] = p[2] ? w[p[0] + i] : x[p[0] + i];
}

kernel void windows(BUFFERS, uint i [[thread_position_in_grid]]) {
    uint row = i / D, taps = p[2], n = p[3];
    uint b = row / (n * taps);
    uint t = row / taps % n + row % taps;
    uint src = t < p[5] ? p[4] + (b * BANK + t) * D : p[0] + (b * n + t - p[5]) / p[6] * D;
    x[p[1] + i] = x[src + i % D];
}

kernel void save_kv(BUFFERS, uint i [[thread_position_in_grid]]) {
    uint dst = p[2] + (p[3] + i / D) % WINDOW * D * 2 + i % D;
    x[dst] = x[p[0] + i];
    x[dst + D] = x[p[1] + i];
}

// Each of eight SIMD groups reduces every eighth key and value. The
// on-chip merge leaves both the prompt and the ring in their native layouts.
kernel void attention(BUFFERS, uint2 g [[threadgroup_position_in_grid]],
                      uint sg [[simdgroup_index_in_threadgroup]], uint lane [[thread_index_in_simdgroup]]) {
    uint j = g.x * 64 + lane * 2, row = g.y * D + j;
    uint len = p[4], start = p[5], recent = p[6];
    uint count = len + recent + p[7];
    device const float *prompt = w + p[3] + g.x * PROMPT * 128 + lane * 2;
    device const float *ring = x + p[2] + j;
    float2 q = *((device float2 *)(x + p[0] + row));
    float2 query = p[10] ? q + *((device const float2 *)(w + p[8] + j)) : q;
    float2 rel = p[10] ? q + *((device const float2 *)(w + p[9] + j)) : q;
    float peak = -1.e30f, z = 0.f;
    float2 sum = 0.f;
    for (uint i = sg; i < count; i += 8) {
        uint slot = (WINDOW + start - recent + i - len) % WINDOW;
        device const float *key = i < len ? prompt + i * 128 : ring + slot * D * 2;
        float s = dot(query, *((device const float2 *)key));
        if (p[10]) {
            uint pos = p[10] + (MAX_FRAMES + len + recent + g.y - i) * D + j;
            s += dot(rel, *((device const float2 *)(w + pos)));
        }
        float2 v = *((device const float2 *)(key + (i < len ? 64 : D)));
        s = simd_sum(s) * 0.125f;
        float high = max(peak, s);
        float a = exp(peak - high), b = exp(s - high);
        sum = sum * a + v * b;
        z = z * a + b;
        peak = high;
    }
    threadgroup float2 sums[8][32], weights[8];
    sums[sg][lane] = sum;
    if (lane == 0) weights[sg] = float2(peak, z);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg != 0) return;
    for (uint i = 1; i < 8; ++i) peak = max(peak, weights[i].x);
    sum = 0.f;
    z = 0.f;
    for (uint i = 0; i < 8; ++i) {
        float a = exp(weights[i].x - peak);
        sum += sums[i][lane] * a;
        z += weights[i].y * a;
    }
    *((device float2 *)(x + p[1] + row)) = sum / z;
}

kernel void condition(BUFFERS, uint r [[threadgroup_position_in_grid]], uint d [[thread_index_in_threadgroup]]) {
    uint at = p[0] + r * 320 + d, src = r % p[4] * 80 + d;
    x[at] = x[p[2] + src];
    x[at + 80] = r < p[4] ? x[p[1] + src] : 0.f;
    x[at + 160] = r < p[4] ? w[p[3] + d] : 0.f;
    x[at + 240] = 0.f;
}

kernel void euler(BUFFERS, uint i [[thread_position_in_grid]]) {
    x[p[1] + i] += as_type<float>(p[3]) * (1.7f * x[p[0] + i] - 0.7f * x[p[0] + p[2] + i]);
}
"#;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gguf_requires_both_five_step_cache_axes() {
        let att = [128, 302, 640, 2];
        let cnn = [1024, 2, 80, 2];
        validate_cache(&att, &cnn).unwrap();
        let old_att = [128, 302, 1280, 2];
        let old_cnn = [1024, 2, 160, 2];
        for (a, c) in [(old_att, old_cnn), (att, old_cnn), (old_att, cnn),
            ([128, 302, 641, 2], cnn), (att, [1024, 2, 80, 1])]
        {
            assert!(validate_cache(&a, &c).unwrap_err().contains("5-step"));
        }
        assert!(validate_cache(&att[..2], &[]).is_err());
    }

    #[test]
    fn prompt_is_preserved_when_generated_attention_wraps() {
        let mut engine = Engine {
            data: vec![0.; PROMPT * D * 2],
            state: vec![0.; KV + WINDOW * 2 * D],
            #[cfg(target_os = "macos")]
            gpu: None,
        };
        // One prompt row and a full rolling window with uniform attention.
        for h in 0..HEADS {
            let at = h * PROMPT * HEAD * 2 + HEAD;
            engine.data[at..at + HEAD].fill(2.);
        }
        let mut history = History { slot: 0, prompt: 0, length: 1, previous: 0 };
        let allocs = crate::test_alloc::measured(|| {
            for i in 0..10 {
                engine.state[V..V + 8 * D].fill(i as f32);
                engine.attend(history, 8, 0, None).unwrap();
                history.previous += 8;
            }
        });
        assert_eq!(allocs, 0);
        let expected = (2. + (2..10).sum::<usize>() as f32 * 8.) / (WINDOW + 1) as f32;
        assert!(engine.state[MIX..MIX + 8 * D].iter().all(|&x| (x - expected).abs() < 1e-5));
    }
}
