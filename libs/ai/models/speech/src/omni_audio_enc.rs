//! MiniCPM-o's encoder-only Whisper GGUF. One worker owns the encoder and
//! scratch. Keep a separate stream per microphone, and use None for clips
//! (e.g. a voice reference) that must not see the microphone's history.

use makepad_ai_loader::{
    formats::gguf::{GgufArray, GgufFile, GgufTensorInfo, GgufValue},
    quant::{f16_to_f32, f32_to_f16_rn, TensorType},
};
use std::path::Path;

const WIDTH: usize = 1024;
const HEAD: usize = 64;
const HEADS: usize = WIDTH / HEAD;
const FF: usize = 4 * WIDTH;
const BLOCKS: usize = 24;
const CONTEXT: usize = 1500;
const EMBED: usize = 2048;
const MELS: usize = 80;
const FFT: usize = 400;
const BINS: usize = FFT / 2 + 1;
const HOP: usize = 160;
const STRIDE: usize = 2 * HOP;
const UNIT: usize = 16_000;
const LOOKAHEAD: usize = 560;
const TAIL: usize = LOOKAHEAD + STRIDE + FFT / 2;
const MAX_MELS: usize = (UNIT + 2 * STRIDE) / HOP;
const MAX_ROWS: usize = UNIT.div_ceil(STRIDE);

type Result<T> = std::result::Result<T, String>;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum AudioBackend {
    Cpu,
    Metal,
    Cuda,
}

fn check_tensor(info: &GgufTensorInfo, ty: TensorType, dims: &[u64]) -> Result<()> {
    if info.tensor_type != ty || info.dimensions != dims {
        return Err(format!("{} expected {ty:?} {dims:?}, got {:?} {:?}",
            info.name, info.tensor_type, info.dimensions));
    }
    Ok(())
}

fn tensor(file: &GgufFile, name: &str, ty: TensorType, dims: &[u64]) -> Result<Vec<u8>> {
    check_tensor(file.require_tensor(name).map_err(|e| e.to_string())?, ty, dims)?;
    file.read_tensor_bytes(name).map_err(|e| e.to_string())
}

struct Frontend {
    filters: Vec<f32>,
    hann: [f32; FFT],
    phase: [(f32, f32); FFT],
    pool: usize,
}

impl Frontend {
    fn load<'a>(get: impl Fn(&str) -> Option<&'a GgufValue>) -> Result<Self> {
        if get("general.architecture").and_then(GgufValue::as_string)
            .map(|s| s.as_bytes()) != Some(b"whisper") {
            return Err("expected a Whisper audio GGUF".into());
        }
        let dimension = |name, expected| match get(name) {
            Some(GgufValue::Uint32(n)) if *n as usize == expected => Ok(*n as usize),
            _ => Err(format!("audio GGUF needs {name} = {expected}")),
        };
        dimension("encoder_attention_heads", HEADS)?;
        dimension("encoder_ffn_dim", FF)?;
        dimension("encoder_layers", BLOCKS)?;
        dimension("d_model", WIDTH)?;
        let pool = dimension("audio_pool_step", 5)?;
        let mels = dimension("n_mel", MELS)?;
        let bins = dimension("n_fft", BINS)?;
        let Some(GgufArray::Float32(filters)) = get("filters").and_then(GgufValue::as_array) else {
            return Err("missing F32 Whisper mel filters".into());
        };
        if filters.len() != mels * bins || filters.chunks_exact(bins).any(|row|
            !row.iter().any(|&v| v > 0.0) || row.iter().any(|&v| !v.is_finite() || v < 0.0)) {
            return Err("invalid Whisper mel filter bank".into());
        }
        let phase = std::array::from_fn(|i| {
            let (s, c) = (std::f64::consts::TAU * i as f64 / FFT as f64).sin_cos();
            (c as f32, -s as f32)
        });
        Ok(Self {
            filters: filters.to_vec(),
            hann: std::array::from_fn(|i| 0.5 - 0.5 * phase[i].0),
            phase, pool,
        })
    }

    // A 20 x 20 factorization of the 400-point real DFT. The second pass
    // needs just the nonnegative frequencies. No ASR silence extension.
    fn mel(&self, pcm: &[f32], tail: &[f32], plan: Slice, work: &mut MelScratch) {
        let data = &mut work.mel[..plan.mels * MELS];
        let mut max = -10.0f32;
        for (frame, row) in data.chunks_exact_mut(MELS).enumerate() {
            let center = plan.first + (frame * HOP) as isize;
            for (i, dst) in work.window.iter_mut().enumerate() {
                let t = center + i as isize - (FFT / 2) as isize;
                let sample = if t < 0 && !tail.is_empty() {
                    tail[(tail.len() as isize + t) as usize]
                } else {
                    // Centered STFT, reflect at clip boundaries.
                    let t = t.unsigned_abs();
                    let index = if t < pcm.len() { t } else {
                        (2 * pcm.len() - 2).saturating_sub(t)
                    };
                    pcm[index]
                };
                *dst = sample * self.hann[i];
            }
            for k in 0..20 {
                for j in 0..20 {
                    let mut re = 0.0;
                    let mut im = 0.0;
                    for p in 0..20 {
                        let (c, s) = self.phase[(k * p % 20) * 20];
                        let x = work.window[p * 20 + j];
                        re += c * x;
                        im += s * x;
                    }
                    work.partial[k * 20 + j] = (re, im);
                }
            }
            for (k, power) in work.power.iter_mut().enumerate() {
                let mut re = 0.0;
                let mut im = 0.0;
                for j in 0..20 {
                    let (x, y) = work.partial[(k % 20) * 20 + j];
                    let (c, s) = self.phase[k * j % FFT];
                    re += x * c - y * s;
                    im += y * c + x * s;
                }
                *power = re * re + im * im;
            }
            for (dst, filter) in row.iter_mut().zip(self.filters.chunks_exact(BINS)) {
                let mut energy = 0.0f32;
                for (&weight, &power) in filter.iter().zip(&work.power) {
                    energy += weight * power;
                }
                *dst = energy.max(1e-10).log10();
                max = max.max(*dst);
            }
        }
        for x in data {
            *x = (x.max(max - 8.0) + 4.0) * 0.25;
        }
    }
}

struct MelScratch {
    window: [f32; FFT],
    partial: [(f32, f32); FFT],
    power: [f32; BINS],
    mel: Vec<f32>,
}

impl MelScratch {
    fn new() -> Self {
        Self {
            window: [0.0; FFT], partial: [(0.0, 0.0); FFT], power: [0.0; BINS],
            mel: vec![0.0; MAX_MELS * MELS],
        }
    }
}

#[derive(Clone, Copy)]
struct Slice {
    first: isize,
    mels: usize,
    skip: usize,
    rows: usize,
    pos: usize,
    next_phase: isize,
}

impl Slice {
    fn new(samples: usize, pos: usize, phase: isize, streaming: bool) -> Result<Self> {
        let prime = streaming && pos == 0 && samples == UNIT + LOOKAHEAD;
        if samples == 0 || (samples > UNIT && !prime) {
            return Err("expected 1..16000 samples or an initial 16560-sample stream unit".into());
        }
        // phase is the next strided CNN center relative to the PCM boundary.
        // On FC's 1035 ms prime, keep 35 ms of real right context thereafter.
        let lookahead = if prime || phase < 0 { LOOKAHEAD } else { 0 };
        let valid = samples as isize - phase - lookahead as isize;
        let valid = valid.max(0) as usize;
        let rows = valid.div_ceil(STRIDE);
        let skip = if pos == 0 { 0 } else { 2 };
        let first = phase - (skip * HOP) as isize;
        // The 35 ms prime supplies two suffix frames plus STFT support.
        let suffix = if lookahead == 0 { 0 } else { 2 };
        let mels = valid.div_ceil(HOP) + skip + suffix;
        Ok(Self {
            first, mels, skip, rows, pos,
            next_phase: phase + (rows * STRIDE) as isize - samples as isize,
        })
    }
}

struct Pool {
    sum: Vec<f32>,
    count: usize,
}

impl Pool {
    fn new() -> Self {
        Self { sum: vec![0.0; EMBED], count: 0 }
    }

    fn reset(&mut self) {
        self.sum.fill(0.0);
        self.count = 0;
    }

    fn push(&mut self, frames: &[f32], step: usize, output: &mut Vec<f32>) {
        output.clear();
        for row in frames.chunks_exact(self.sum.len()) {
            for (sum, &x) in self.sum.iter_mut().zip(row) {
                *sum += x;
            }
            self.count += 1;
            if self.count == step {
                output.extend(self.sum.iter().map(|&x| x / step as f32));
                self.reset();
            }
        }
    }
}

// One graph for CPU, CUDA and Metal. Matrices stay packed in GGML order.
// The three-tap convolution weights consume [channel, tap] columns.
struct Linear<D: Device> {
    weight: D::Matrix,
    bias: Option<D::Buffer>,
    input: usize,
    output: usize,
}

struct Norm<D: Device> {
    scale: D::Buffer,
    bias: D::Buffer,
}

struct Block<D: Device> {
    attn: Norm<D>,
    q: Linear<D>,
    k: Linear<D>,
    v: Linear<D>,
    out: Linear<D>,
    mlp: Norm<D>,
    up: Linear<D>,
    down: Linear<D>,
}

struct Encoder<D: Device> {
    device: D,
    conv1: Linear<D>,
    conv2: Linear<D>,
    positions: D::Buffer,
    blocks: Vec<Block<D>>,
    post: Norm<D>,
    linear1: Linear<D>,
    linear2: Linear<D>,
}

#[derive(Clone, Copy)]
#[repr(u32)]
enum Activation {
    Identity,
    Gelu,
    Relu,
}

struct Kv<B> {
    key: B,
    value: B,
    capacity: usize,
}

struct Work<D: Device> {
    mel: D::Buffer,
    wide: D::Buffer,
    x: D::Buffer,
    norm: D::Buffer,
    q: D::Buffer,
    k: D::Buffer,
    v: D::Buffer,
    context: D::Buffer,
    local: Kv<D::Half>,
}

trait Device: Sized {
    type Matrix;
    type Buffer;
    type Half;

    fn matrix(&self, bytes: Vec<u8>) -> Result<Self::Matrix>;
    fn vector(&self, bytes: Vec<u8>) -> Result<Self::Buffer>;
    fn buffer(&self, size: usize) -> Result<Self::Buffer>;
    fn half(&self, size: usize) -> Result<Self::Half>;
    fn begin(&self, input: &[f32], mel: &mut Self::Buffer) -> Result<()>;
    fn finish(&self, output: &Self::Buffer, projected: &mut [f32]) -> Result<()>;
    fn abort(&self) {}
    fn unfold(&self, x: &Self::Buffer, rows: usize, channels: usize, stride: usize,
        offset: usize, count: usize, columns: &mut Self::Buffer) -> Result<()>;
    fn linear(&self, x: &Self::Buffer, layer: &Linear<Self>, rows: usize,
        act: Activation, residual: Option<&mut Self::Buffer>, y: &mut Self::Buffer) -> Result<()>;
    fn position(&self, x: &mut Self::Buffer, pe: &Self::Buffer, plan: Slice) -> Result<()>;
    fn norm(&self, x: &Self::Buffer, layer: &Norm<Self>, rows: usize, y: &mut Self::Buffer) -> Result<()>;
    fn attend(&self, work: &mut Work<Self>, kv: Option<&mut Kv<Self::Half>>, plan: Slice) -> Result<()>;

    fn cache(&self, capacity: usize) -> Result<Kv<Self::Half>> {
        Ok(Kv {
            key: self.half(capacity * WIDTH)?,
            value: self.half(capacity * WIDTH)?,
            capacity,
        })
    }
}

impl<D: Device> Work<D> {
    fn new(d: &D) -> Result<Self> {
        let row = || d.buffer(MAX_ROWS * WIDTH);
        Ok(Work {
            mel: d.buffer(MAX_MELS * MELS)?,
            wide: d.buffer(MAX_ROWS * FF)?,
            x: d.buffer(MAX_MELS * WIDTH)?,
            norm: d.buffer(MAX_ROWS * EMBED)?,
            q: row()?, k: row()?, v: row()?, context: row()?,
            local: d.cache(MAX_ROWS)?,
        })
    }
}

impl<D: Device> Encoder<D> {
    fn load(file: &GgufFile, device: D) -> Result<Self> {
        let vector = |name: &str, shape: &[u64]| {
            device.vector(tensor(file, name, TensorType::F32, shape)?)
        };
        let norm = |name: &str| -> Result<_> {
            Ok(Norm {
                scale: vector(&format!("{name}.weight"), &[WIDTH as u64])?,
                bias: vector(&format!("{name}.bias"), &[WIDTH as u64])?,
            })
        };
        let linear = |name: &str, input: usize, output: usize, conv: bool, bias: bool| -> Result<_> {
            let (k, n) = (input as u64, output as u64);
            let shape = [3, k, n];
            let bshape = [1, n];
            let start = usize::from(!conv);
            Ok(Linear {
                weight: device.matrix(tensor(file, &format!("{name}.weight"),
                    TensorType::F16, &shape[start..])?)?,
                bias: if bias { Some(vector(&format!("{name}.bias"), &bshape[start..])?) } else { None },
                input: if conv { 3 * input } else { input },
                output,
            })
        };
        let mut blocks = Vec::with_capacity(BLOCKS);
        for i in 0..BLOCKS {
            let name = format!("encoder.blocks.{i}");
            let projection = |suffix, input, output| {
                linear(&format!("{name}.{suffix}"), input, output, false, suffix != "attn.key")
            };
            blocks.push(Block {
                attn: norm(&format!("{name}.attn_ln"))?,
                q: projection("attn.query", WIDTH, WIDTH)?,
                k: projection("attn.key", WIDTH, WIDTH)?,
                v: projection("attn.value", WIDTH, WIDTH)?,
                out: projection("attn.out", WIDTH, WIDTH)?,
                mlp: norm(&format!("{name}.mlp_ln"))?,
                up: projection("mlp.0", WIDTH, FF)?,
                down: projection("mlp.2", FF, WIDTH)?,
            });
        }
        Ok(Self {
            conv1: linear("encoder.conv1", MELS, WIDTH, true, true)?,
            conv2: linear("encoder.conv2", WIDTH, WIDTH, true, true)?,
            positions: vector("encoder.positional_embedding", &[WIDTH as u64, CONTEXT as u64])?,
            blocks,
            post: norm("encoder.ln_post")?,
            linear1: linear("audio_projector.linear1", WIDTH, EMBED, false, true)?,
            linear2: linear("audio_projector.linear2", EMBED, EMBED, false, true)?,
            device,
        })
    }

    fn caches(&self, capacity: usize) -> Result<Vec<Kv<D::Half>>> {
        (0..BLOCKS).map(|_| self.device.cache(capacity)).collect()
    }

    fn run(&self, mel: &[f32], p: Slice, w: &mut Work<D>, cache: &mut [Kv<D::Half>],
        projected: &mut [f32]) -> Result<()> {
        let d = &self.device;
        let n = p.rows;
        let result = (|| {
            d.begin(mel, &mut w.mel)?;
            d.unfold(&w.mel, p.mels, MELS, 1, 0, p.mels, &mut w.wide)?;
            d.linear(&w.wide, &self.conv1, p.mels, Activation::Gelu, None, &mut w.x)?;
            d.unfold(&w.x, p.mels, WIDTH, 2, p.skip, n, &mut w.wide)?;
            d.linear(&w.wide, &self.conv2, n, Activation::Gelu, None, &mut w.x)?;
            d.position(&mut w.x, &self.positions, p)?;
            for (i, b) in self.blocks.iter().enumerate() {
                d.norm(&w.x, &b.attn, n, &mut w.norm)?;
                d.linear(&w.norm, &b.q, n, Activation::Identity, None, &mut w.q)?;
                d.linear(&w.norm, &b.k, n, Activation::Identity, None, &mut w.k)?;
                d.linear(&w.norm, &b.v, n, Activation::Identity, None, &mut w.v)?;
                d.attend(w, cache.get_mut(i), p)?;
                d.linear(&w.context, &b.out, n, Activation::Identity, Some(&mut w.norm), &mut w.x)?;
                d.norm(&w.x, &b.mlp, n, &mut w.norm)?;
                d.linear(&w.norm, &b.up, n, Activation::Gelu, None, &mut w.wide)?;
                d.linear(&w.wide, &b.down, n, Activation::Identity, Some(&mut w.norm), &mut w.x)?;
            }
            d.norm(&w.x, &self.post, n, &mut w.norm)?;
            project(d, &self.linear1, &self.linear2, n, &mut w.norm, &mut w.wide)?;
            d.finish(&w.norm, projected)
        })();
        if result.is_err() {
            d.abort();
        }
        result
    }
}

fn project<D: Device>(d: &D, first: &Linear<D>, second: &Linear<D>, rows: usize,
    frames: &mut D::Buffer, hidden: &mut D::Buffer) -> Result<()> {
    d.linear(frames, first, rows, Activation::Relu, None, hidden)?;
    d.linear(hidden, second, rows, Activation::Identity, None, frames)
}

enum Host {
    Cpu,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    Cuda(cuda::Cuda),
}

enum Matrix {
    Cpu(Vec<u8>),
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    Cuda(cuda::Weight),
}

fn cpu_matmul(w: &[u8], x: &[f32], y: &mut [f32], k: usize, n: usize) {
    // Expand each F16 weight once per slice, one output channel at a time.
    let mut weights = [0.0; FF];
    for (col, row) in w.chunks_exact(2 * k).enumerate() {
        for (dst, pair) in weights[..k].iter_mut().zip(row.chunks_exact(2)) {
            *dst = f16_to_f32(u16::from_le_bytes([pair[0], pair[1]]));
        }
        for (input, output) in x.chunks_exact(k).zip(y.chunks_exact_mut(n)) {
            let mut acc = [0.0; 8];
            for (a, b) in input.chunks_exact(8).zip(weights[..k].chunks_exact(8)) {
                for j in 0..8 {
                    acc[j] += a[j] * b[j];
                }
            }
            output[col] = acc.iter().sum::<f32>() + input[k / 8 * 8..].iter()
                .zip(&weights[k / 8 * 8..k]).map(|(a, b)| a * b).sum::<f32>();
        }
    }
}

impl Device for Host {
    type Matrix = Matrix;
    type Buffer = Vec<f32>;
    type Half = Vec<u16>;

    fn matrix(&self, bytes: Vec<u8>) -> Result<Matrix> {
        match self {
            Host::Cpu => Ok(Matrix::Cpu(bytes)),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            Host::Cuda(cuda) => Ok(Matrix::Cuda(cuda.weight(&bytes)?)),
        }
    }

    fn vector(&self, bytes: Vec<u8>) -> Result<Vec<f32>> {
        Ok(bytes.chunks_exact(4).map(|p| f32::from_le_bytes(p.try_into().unwrap())).collect())
    }

    fn buffer(&self, size: usize) -> Result<Vec<f32>> { Ok(vec![0.0; size]) }
    fn half(&self, size: usize) -> Result<Vec<u16>> { Ok(vec![0; size]) }

    fn begin(&self, input: &[f32], mel: &mut Vec<f32>) -> Result<()> {
        mel[..input.len()].copy_from_slice(input);
        Ok(())
    }

    fn finish(&self, output: &Vec<f32>, projected: &mut [f32]) -> Result<()> {
        projected.copy_from_slice(&output[..projected.len()]);
        Ok(())
    }

    fn unfold(&self, x: &Vec<f32>, rows: usize, channels: usize, stride: usize,
        offset: usize, count: usize, columns: &mut Vec<f32>) -> Result<()> {
        for t in 0..count {
            let center = offset + stride * t;
            for c in 0..channels {
                let col = (t * channels + c) * 3;
                for tap in 0..3 {
                    let i = (center + tap).wrapping_sub(1);
                    columns[col + tap] = if i < rows { x[i * channels + c] } else { 0.0 };
                }
            }
        }
        Ok(())
    }

    fn linear(&self, x: &Vec<f32>, layer: &Linear<Self>, rows: usize,
        act: Activation, residual: Option<&mut Vec<f32>>, y: &mut Vec<f32>) -> Result<()> {
        let (k, n) = (layer.input, layer.output);
        let x = &x[..rows * k];
        let y = &mut y[..rows * n];
        // Reuse the consumed normalization buffer for residual input.
        let saved = residual.map(|buffer| {
            buffer[..y.len()].copy_from_slice(y);
            &buffer[..y.len()]
        });
        match (self, &layer.weight) {
            (Host::Cpu, Matrix::Cpu(w)) => cpu_matmul(w, x, y, k, n),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            (Host::Cuda(cuda), Matrix::Cuda(w)) => cuda.matmul(w, x, y, k, n)?,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            _ => return Err("wrong audio weight backend".into()),
        }
        for (i, dst) in y.iter_mut().enumerate() {
            let v = *dst + layer.bias.as_ref().map_or(0.0, |bias| bias[i % n]);
            *dst = match act {
                Activation::Identity => v,
                Activation::Gelu => 0.5 * v * (1.0 + (0.79788456 * v * (1.0 + 0.044715 * v * v)).tanh()),
                Activation::Relu => v.max(0.0),
            };
            if let Some(values) = saved {
                *dst += values[i];
            }
        }
        Ok(())
    }

    fn position(&self, x: &mut Vec<f32>, pe: &Vec<f32>, p: Slice) -> Result<()> {
        for (v, pos) in x[..p.rows * WIDTH].iter_mut().zip(&pe[p.pos * WIDTH..]) {
            *v += pos;
        }
        Ok(())
    }

    fn norm(&self, x: &Vec<f32>, layer: &Norm<Self>, rows: usize, y: &mut Vec<f32>) -> Result<()> {
        for (src, dst) in x.chunks_exact(WIDTH).zip(y.chunks_exact_mut(WIDTH)).take(rows) {
            let mean = src.iter().sum::<f32>() / WIDTH as f32;
            let var = src.iter().map(|&v| (v - mean) * (v - mean)).sum::<f32>() / WIDTH as f32;
            let inv = (var + 1e-5).sqrt().recip();
            for c in 0..WIDTH {
                dst[c] = (src[c] - mean) * inv * layer.scale[c] + layer.bias[c];
            }
        }
        Ok(())
    }

    fn attend(&self, w: &mut Work<Self>, kv: Option<&mut Kv<Vec<u16>>>, p: Slice) -> Result<()> {
        let kv = kv.unwrap_or(&mut w.local);
        let total = p.pos + p.rows;
        let mut scores = [0.0; CONTEXT];
        for h in 0..HEADS {
            let base = h * kv.capacity * HEAD;
            for i in 0..p.rows {
                let dst = base + (p.pos + i) * HEAD;
                let src = i * WIDTH + h * HEAD;
                for j in 0..HEAD {
                    kv.key[dst + j] = f32_to_f16_rn(w.k[src + j]);
                    kv.value[dst + j] = f32_to_f16_rn(w.v[src + j]);
                }
            }
            for i in 0..p.rows {
                let at = i * WIDTH + h * HEAD;
                let mut max = f32::NEG_INFINITY;
                for (j, score) in scores[..total].iter_mut().enumerate() {
                    let mut dot = 0.0;
                    for c in 0..HEAD {
                        dot += w.q[at + c] * f16_to_f32(kv.key[base + j * HEAD + c]);
                    }
                    *score = dot * 0.125;
                    max = max.max(*score);
                }
                let dst = &mut w.context[at..at + HEAD];
                dst.fill(0.0);
                let mut sum = 0.0;
                for (j, score) in scores[..total].iter().enumerate() {
                    let a = (*score - max).exp();
                    sum += a;
                    for c in 0..HEAD {
                        dst[c] += a * f16_to_f32(kv.value[base + j * HEAD + c]);
                    }
                }
                for v in dst {
                    *v /= sum;
                }
            }
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod cuda {
    use makepad_ai_cuda::driver as gpu;
    use makepad_ai_loader::quant::f32_to_f16_rn;
    use std::{cell::RefCell, ffi::c_void, mem::size_of_val, ptr::NonNull};

    struct Buffer {
        ptr: NonNull<c_void>,
        bytes: usize,
        device: i32,
    }

    impl Buffer {
        fn new(bytes: usize) -> Result<Self, String> {
            let device = gpu::current_device().map_err(|e| e.to_string())?;
            // SAFETY: this buffer owns the entire allocation until Drop.
            let ptr = unsafe { gpu::malloc(bytes) }.map_err(|e| e.to_string())?;
            Ok(Self { ptr, bytes, device })
        }
    }

    impl Drop for Buffer {
        fn drop(&mut self) {
            // SAFETY: no outstanding host transfers, and cudaFree orders against GEMM.
            let _ = unsafe { gpu::free(self.ptr) };
        }
    }

    pub(super) struct Weight(Buffer);

    // One encoder worker owns the handle and the reusable activation buffers.
    pub(super) struct Cuda {
        handle: gpu::cublasHandle_t,
        staging: RefCell<Box<[u16]>>,
        input: Buffer,
        output: Buffer,
    }

    impl Cuda {
        pub(super) fn new(capacity: usize) -> Result<Self, String> {
            if capacity == 0 || capacity > i32::MAX as usize || capacity > usize::MAX / 4 {
                return Err("invalid CUDA audio activation size".into());
            }
            let input = Buffer::new(capacity * 2)?;
            let output = Buffer::new(capacity * 4)?;
            let staging = RefCell::new(vec![0; capacity].into_boxed_slice());
            let handle = gpu::cublas_create().map_err(|e| e.to_string())?;
            Ok(Self { handle, staging, input, output })
        }

        pub(super) fn weight(&self, packed: &[u8]) -> Result<Weight, String> {
            let w = Buffer::new(packed.len())?;
            // SAFETY: both ranges have w.bytes bytes and the copy is synchronous.
            unsafe {
                gpu::check(gpu::cudaMemcpy(w.ptr.as_ptr(), packed.as_ptr().cast(),
                    w.bytes, gpu::CUDA_MEMCPY_HOST_TO_DEVICE))
            }.map_err(|e| e.to_string())?;
            Ok(Weight(w))
        }

        pub(super) fn matmul(
            &self, weight: &Weight, x: &[f32], y: &mut [f32], k: usize, n: usize,
        ) -> Result<(), String> {
            let w = &weight.0;
            if w.device != self.input.device ||
                gpu::current_device().map_err(|e| e.to_string())? != self.input.device {
                return Err("CUDA audio encoder device changed".into());
            }
            let mut staging = self.staging.borrow_mut();
            if k == 0 || n == 0 || x.is_empty() || x.len() % k != 0 ||
                x.len() > staging.len() || y.len() > staging.len() ||
                (x.len() / k).checked_mul(n) != Some(y.len()) ||
                k.checked_mul(n).and_then(|v| v.checked_mul(2)) != Some(w.bytes) {
                return Err("invalid CUDA audio matrix shape".into());
            }
            let input = &mut staging[..x.len()];
            for (dst, &src) in input.iter_mut().zip(x) {
                *dst = f32_to_f16_rn(src);
            }
            // cuBLAS column-major view: Yᵀ[n,m] = W[n,k] Xᵀ[k,m].
            let (m, k, n) = ((x.len() / k) as i32, k as i32, n as i32);
            // SAFETY: the checks above bound each matrix by its own allocation.
            // Copies and GEMM share the default stream. The synchronous read
            // finishes before returning the caller's exclusive output slice.
            unsafe {
                gpu::check(gpu::cudaMemcpy(self.input.ptr.as_ptr(), input.as_ptr().cast(),
                    size_of_val(input), gpu::CUDA_MEMCPY_HOST_TO_DEVICE)).map_err(|e| e.to_string())?;
                gpu::cublas_gemm_ex(self.handle, gpu::CUBLAS_OP_T, gpu::CUBLAS_OP_N,
                    n, m, k, &1.0, w.ptr.as_ptr(), gpu::CUDA_R_16F, k,
                    self.input.ptr.as_ptr(), gpu::CUDA_R_16F, k,
                    &0.0, self.output.ptr.as_ptr(), gpu::CUDA_R_32F, n,
                    gpu::CUBLAS_COMPUTE_32F, gpu::CUBLAS_GEMM_DEFAULT).map_err(|e| e.to_string())?;
                gpu::check(gpu::cudaMemcpy(y.as_mut_ptr().cast(), self.output.ptr.as_ptr(),
                    size_of_val(y), gpu::CUDA_MEMCPY_DEVICE_TO_HOST)).map_err(|e| e.to_string())
            }
        }
    }

    impl Drop for Cuda {
        fn drop(&mut self) {
            let _ = gpu::cublas_destroy(self.handle);
        }
    }
}

enum Engine {
    Host(Encoder<Host>),
    #[cfg(target_os = "macos")]
    Metal(Encoder<metal::Metal>),
}

enum Buffers {
    Host(Work<Host>),
    #[cfg(target_os = "macos")]
    Metal(Work<metal::Metal>),
}

enum Cache {
    Host(Vec<Kv<Vec<u16>>>),
    #[cfg(target_os = "macos")]
    Metal(Vec<Kv<makepad_ai_metal::MetalBuffer>>),
}

pub struct OmniAudioEncoder {
    front: Frontend,
    engine: Engine,
}

/// Temporary storage, reusable across independent streams on the same worker.
pub struct AudioEncodeScratch {
    mel: MelScratch,
    buffers: Buffers,
    projected: Vec<f32>,
    standalone: Pool,
    output: Vec<f32>,
}

/// Session-owned history. Cache rows beyond position() are never read.
pub struct OmniAudioStreamState {
    cache: Cache,
    pos: usize,
    capacity: usize,
    phase: isize,
    tail: [f32; TAIL],
    pending: Pool,
}

impl OmniAudioStreamState {
    /// Next Whisper positional embedding, in 20 ms frames.
    pub fn position(&self) -> usize { self.pos }

    pub fn reset(&mut self) {
        self.pos = 0;
        self.phase = 0;
        self.tail.fill(0.0);
        self.pending.reset();
    }

    fn advance(&mut self, pcm: &[f32], p: Slice) {
        let n = pcm.len().min(TAIL);
        self.tail.copy_within(n.., 0);
        self.tail[TAIL - n..].copy_from_slice(&pcm[pcm.len() - n..]);
        self.pos += p.rows;
        self.phase = p.next_phase;
    }
}

impl OmniAudioEncoder {
    pub fn load(path: &Path, backend: AudioBackend) -> Result<Self> {
        let file = GgufFile::open(path).map_err(|e| e.to_string())?;
        let front = Frontend::load(|name| file.get_value(name))?;
        if file.tensors.len() != 11 + 15 * BLOCKS {
            return Err(format!("unexpected audio tensor count {}", file.tensors.len()));
        }
        let engine = match backend {
            AudioBackend::Cpu => Engine::Host(Encoder::load(&file, Host::Cpu)?),
            #[cfg(target_os = "macos")]
            AudioBackend::Metal => Engine::Metal(Encoder::load(&file, metal::Metal::new()?)?),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            AudioBackend::Cuda => {
                let device = Host::Cuda(cuda::Cuda::new(MAX_ROWS * FF)?);
                Engine::Host(Encoder::load(&file, device)?)
            }
            _ => return Err(format!("{backend:?} audio backend unavailable on this target")),
        };
        Ok(Self { front, engine })
    }

    pub fn scratch(&self) -> Result<AudioEncodeScratch> {
        let buffers = match &self.engine {
            Engine::Host(e) => Buffers::Host(Work::new(&e.device)?),
            #[cfg(target_os = "macos")]
            Engine::Metal(e) => Buffers::Metal(Work::new(&e.device)?),
        };
        Ok(AudioEncodeScratch {
            mel: MelScratch::new(), buffers,
            projected: vec![0.0; MAX_ROWS * EMBED],
            standalone: Pool::new(),
            output: Vec::with_capacity(MAX_ROWS.div_ceil(self.front.pool) * EMBED),
        })
    }

    /// The full learned position table covers 30 seconds. Shorter epochs can
    /// reserve less persistent KV memory with stream_state_for().
    pub fn stream_state(&self) -> Result<OmniAudioStreamState> {
        self.stream_state_for(CONTEXT)
    }

    /// Each frame takes 24 x 2 x 1024 half words. At the end of an epoch the
    /// caller must reset explicitly, so no past context is silently evicted.
    pub fn stream_state_for(&self, frames: usize) -> Result<OmniAudioStreamState> {
        if !(1..=CONTEXT).contains(&frames) {
            return Err("Whisper stream capacity must be 1..=1500 frames".into());
        }
        let cache = match &self.engine {
            Engine::Host(e) => Cache::Host(e.caches(frames)?),
            #[cfg(target_os = "macos")]
            Engine::Metal(e) => Cache::Metal(e.caches(frames)?),
        };
        Ok(OmniAudioStreamState {
            cache, pos: 0, capacity: frames, phase: 0, tail: [0.0; TAIL], pending: Pool::new(),
        })
    }

    /// Accept 16 kHz mono samples in slices of up to one second. A stream
    /// may start with 1035 ms to prime right context. The returned rows are
    /// 2048 floats each. Incomplete pools persist only in streaming mode.
    /// Very short chunks can advance the stream without yielding a row.
    pub fn encode<'a>(&self, pcm: &[f32], mut state: Option<&mut OmniAudioStreamState>,
        scratch: &'a mut AudioEncodeScratch) -> Result<&'a [f32]> {
        if pcm.iter().any(|sample| !sample.is_finite()) {
            return Err("nonfinite audio input".into());
        }
        let (p, tail) = if let Some(s) = &state {
            let p = Slice::new(pcm.len(), s.pos, s.phase, true)?;
            if p.pos + p.rows > s.capacity {
                return Err("Whisper context full; reset the audio stream before encoding".into());
            }
            (p, if p.pos == 0 { &[][..] } else { &s.tail[..] })
        } else {
            (Slice::new(pcm.len(), 0, 0, false)?, &[][..])
        };
        if p.rows == 0 {
            if let Some(s) = state {
                s.advance(pcm, p);
            }
            return Ok(&[]);
        }
        self.front.mel(pcm, tail, p, &mut scratch.mel);
        let mel = &scratch.mel.mel[..p.mels * MELS];
        let projected = &mut scratch.projected[..p.rows * EMBED];
        let cache = state.as_mut().map(|s| &mut s.cache);
        match (&self.engine, &mut scratch.buffers, cache) {
            (Engine::Host(e), Buffers::Host(w), Some(Cache::Host(kv))) => e.run(mel, p, w, kv, projected)?,
            (Engine::Host(e), Buffers::Host(w), None) => e.run(mel, p, w, &mut [], projected)?,
            #[cfg(target_os = "macos")]
            (Engine::Metal(e), Buffers::Metal(w), Some(Cache::Metal(kv))) => e.run(mel, p, w, kv, projected)?,
            #[cfg(target_os = "macos")]
            (Engine::Metal(e), Buffers::Metal(w), None) => e.run(mel, p, w, &mut [], projected)?,
            #[cfg(target_os = "macos")]
            _ => return Err("audio scratch or stream backend mismatch".into()),
        }
        let pool = if let Some(s) = state {
            s.advance(pcm, p);
            &mut s.pending
        } else {
            scratch.standalone.reset();
            &mut scratch.standalone
        };
        pool.push(projected, self.front.pool, &mut scratch.output);
        Ok(&scratch.output)
    }
}

#[cfg(target_os = "macos")]
mod metal {
    use super::*;
    use makepad_ai_metal::{
        BufferStorageMode::Shared, FunctionConstant, FunctionConstantValue::{self, Bool, Int16, Int32},
        MetalBuffer as Buffer, MetalBufferBindingRef, MetalPipeline as Pipeline,
        MetalPipelineDescriptor, MetalRuntime, MetalSize,
    };

    // The matmuls (including the two unfolded convolutions) and attention
    // use the same GGML kernels as Whisper. Only the time-major packing,
    // residual epilogues and streamed cache addressing differ.
    const SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void upload_mel(constant float *x, device float *y, uint i [[thread_position_in_grid]]) {
    y[i] = x[i];
}
kernel void unfold(constant uint *p, device const float *x, device float *y,
                   uint i [[thread_position_in_grid]]) {
    if (i >= p[0]) return;
    uint c = i / 3 % p[1];
    uint t = p[3] + (i / 3 / p[1]) * p[2] + i % 3 - 1;
    y[i] = t < p[4] ? x[t * p[1] + c] : 0.0f;
}
kernel void epilogue(constant uint *p, device const float *x, device const float *bias,
                     device float *y, uint i [[thread_position_in_grid]]) {
    if (i >= p[0]) return;
    float a = x[i] + bias[i % p[1]];
    if (p[2] == 1) a = 0.5f * a * (1.0f + tanh(0.79788456f * a * (1.0f + 0.044715f * a * a)));
    if (p[2] == 2) a = max(a, 0.0f);
    y[i] = p[3] ? y[i] + a : a;
}
kernel void positions(constant uint *p, device float *x, device const float *pe,
                      uint i [[thread_position_in_grid]]) {
    if (i < p[0]) x[i] += pe[p[1] + i];
}
kernel void affine_norm(constant uint *p, device const float *x, device const float *scale,
                        device const float *bias, device float *y,
                        uint t [[threadgroup_position_in_grid]], uint lane [[thread_index_in_simdgroup]]) {
    uint start = t * p[0];
    float sum = 0.0f;
    for (uint j = lane; j < p[0]; j += 32) sum += x[start + j];
    float mean = simd_sum(sum) / float(p[0]);
    float ss = 0.0f;
    for (uint j = lane; j < p[0]; j += 32) {
        float a = x[start + j] - mean;
        ss += a * a;
    }
    float inv = rsqrt(simd_sum(ss) / float(p[0]) + 1e-5f);
    for (uint j = lane; j < p[0]; j += 32)
        y[start + j] = (x[start + j] - mean) * inv * scale[j] + bias[j];
}
kernel void append_kv(constant uint *p, device const float *k, device const float *v,
                      device half *keys, device half *values, uint i [[thread_position_in_grid]]) {
    if (i >= p[0]) return;
    uint h = i % p[1] / p[2];
    uint j = (h * p[3] + p[4] + i / p[1]) * p[2] + i % p[2];
    keys[j] = half(k[i]);
    values[j] = half(v[i]);
}
"#;

    pub(super) struct Metal {
        rt: MetalRuntime,
        mm: Pipeline,
        conv1: Pipeline,
        pad: Pipeline,
        flash: [Pipeline; 2],
        upload: Pipeline,
        unfold: Pipeline,
        epilogue: Pipeline,
        positions: Pipeline,
        norm: Pipeline,
        append: Pipeline,
        product: Buffer,
        padding: Buffer,
    }

    fn grid(width: usize, height: usize) -> MetalSize {
        MetalSize { width: width as u64, height: height as u64, depth: 1 }
    }

    impl Metal {
        pub(super) fn new() -> Result<Self> {
            let rt = MetalRuntime::new()?;
            let pipeline = |name: &str, flags: &[(i32, FunctionConstantValue)], smem| {
                rt.get_or_compile_pipeline(&MetalPipelineDescriptor {
                    base_name: name.into(),
                    cache_name: format!("{name}:{flags:?}"),
                    constants: flags.iter().map(|&(idx, value)| FunctionConstant { idx, value }).collect(),
                    smem_bytes: smem, nr0: 0, nr1: 0, nsg: 0,
                })
            };
            let mm = |partial| pipeline("kernel_mul_mm_f16_f32", &[
                (700, Bool(partial)), (701, Bool(true)), (702, Int16(1)),
                (703, Int16(1)), (704, Int16(1)), (705, Int16(1)),
            ], 8192);
            let flash = |pad| pipeline("kernel_flash_attn_ext_f16_dk64_dv64", &[
                (300, Bool(false)), (301, Bool(false)), (302, Bool(false)), (303, Bool(false)),
                (304, Bool(pad)), (310, Bool(false)), (320, Int32(HEAD as i32)),
                (321, Int32(HEAD as i32)), (322, Int32(4)),
            ], 8 * (3 * HEAD + 4 * 64) * 2);
            let ops = rt.compile_msl_pipelines(SOURCE,
                &["upload_mel", "unfold", "epilogue", "positions", "affine_norm", "append_kv"])?;
            Ok(Self {
                mm: mm(false)?, conv1: mm(true)?,
                pad: pipeline("kernel_flash_attn_ext_pad", &[(100, Bool(false)), (125, Int32(64))], 0)?,
                flash: [flash(false)?, flash(true)?],
                upload: ops["upload_mel"].clone(),
                unfold: ops["unfold"].clone(), epilogue: ops["epilogue"].clone(),
                positions: ops["positions"].clone(), norm: ops["affine_norm"].clone(),
                append: ops["append_kv"].clone(),
                product: rt.create_buffer(MAX_ROWS * FF * 4, Shared)?,
                padding: rt.create_buffer(2 * 64 * WIDTH * 2, Shared)?,
                rt,
            })
        }

        // Pack the GGML argument blocks as initialized 32-bit words. Each
        // 64-bit stride has a zero high word for this fixed-size encoder.
        fn dispatch<const N: usize, const B: usize>(&self, op: &Pipeline, args: [u32; N],
            buffers: [&Buffer; B], groups: MetalSize, threads: MetalSize) -> Result<()> {
            let bindings: [_; B] = std::array::from_fn(|i| MetalBufferBindingRef {
                index: (i + 1) as u64, buffer: buffers[i], offset_bytes: 0,
            });
            let smem = [(0, op.smem_bytes)];
            self.rt.dispatch_compute(op, args.map(u32::to_le_bytes).as_flattened(), &bindings,
                if op.smem_bytes == 0 { &[] } else { &smem }, groups, threads)?;
            self.rt.memory_barrier_buffers()
        }

        fn attention(&self, q: &Buffer, kv: &Kv<Buffer>, p: Slice, out: &Buffer) -> Result<()> {
            let rows = p.rows as u32;
            let total = (p.pos + p.rows) as u32;
            let h = HEADS as u32;
            let d = HEAD as u32;
            let stride = d * 2;
            let plane = stride * kv.capacity as u32;
            let span = plane * h;
            let padded = total % 64 != 0;
            let (k, v, pad) = (&kv.key, &kv.value, &self.padding);
            if padded {
                // ggml_metal_kargs_flash_attn_ext_pad, mask unused.
                self.dispatch(&self.pad, [
                    total, h, 1, 0,
                    stride, 0, plane, 0, span, 0, stride, 0, plane, 0, span, 0,
                    rows, 1, 1, 0, 0, 0, 0, 0, 0, 0,
                ], [k, v, q, pad], grid(64, HEADS), grid(32, 1))?;
            }
            // ggml_metal_kargs_flash_attn_ext. Query is [time, head, d],
            // persistent K and V are [head, time, d]. No within-unit mask.
            self.dispatch(&self.flash[padded as usize], [
                rows, h, 1, 0, h * d * 4, 0, d * 4, 0, rows * h * d * 4, 0,
                total, h, 1, d, stride, 0, plane, 0, span, 0,
                d, 0, stride, 0, plane, 0, span, 0,
                rows, 1, 1, 0, 0, 0, 0, 0, 0, 0,
                h, rows, 1, 0.125f32.to_bits(), 0, 1f32.to_bits(), 1f32.to_bits(), h, 0, 0,
            ], [q, k, v, q, q, pad, q, out], grid(p.rows.div_ceil(8), HEADS), grid(32, 4))
        }
    }

    impl Device for Metal {
        type Matrix = Buffer;
        type Buffer = Buffer;
        type Half = Buffer;

        fn matrix(&self, bytes: Vec<u8>) -> Result<Buffer> {
            self.rt.create_buffer_with_bytes(&bytes, Shared)
        }
        fn vector(&self, bytes: Vec<u8>) -> Result<Buffer> { self.matrix(bytes) }
        fn buffer(&self, size: usize) -> Result<Buffer> { self.rt.create_buffer(size * 4, Shared) }
        fn half(&self, size: usize) -> Result<Buffer> { self.rt.create_buffer(size * 2, Shared) }

        fn begin(&self, input: &[f32], mel: &mut Buffer) -> Result<()> {
            // Inline complete rows under Metal's 4 KiB setBytes limit to
            // avoid creating a staging MTLBuffer and a blit per slice.
            const CHUNK: usize = 4096 / (MELS * 4) * MELS;
            self.rt.begin_command_batch()?;
            for (i, chunk) in input.chunks(CHUNK).enumerate() {
                // SAFETY: f32 has no padding. setBytes copies the slice inline.
                let bytes = unsafe { std::slice::from_raw_parts(chunk.as_ptr().cast(), chunk.len() * 4) };
                let dest = MetalBufferBindingRef { index: 1, buffer: mel, offset_bytes: i * CHUNK * 4 };
                self.rt.dispatch_compute(&self.upload, bytes, &[dest], &[],
                    grid(chunk.len() / MELS, 1), grid(MELS, 1))?;
            }
            self.rt.memory_barrier_buffers()
        }

        fn finish(&self, output: &Buffer, projected: &mut [f32]) -> Result<()> {
            self.rt.end_command_batch()?;
            self.rt.with_readable_buffer(output, projected.len() * 4, |bytes| {
                for (dst, src) in projected.iter_mut().zip(bytes.chunks_exact(4)) {
                    *dst = f32::from_le_bytes(src.try_into().unwrap());
                }
                Ok(())
            })
        }

        fn abort(&self) {
            let _ = self.rt.discard_command_batch();
        }

        fn unfold(&self, x: &Buffer, rows: usize, channels: usize, stride: usize,
            offset: usize, count: usize, columns: &mut Buffer) -> Result<()> {
            let n = count * channels * 3;
            self.dispatch(&self.unfold, [n as u32, channels as u32, stride as u32, offset as u32, rows as u32],
                [x, columns], grid(n.div_ceil(256), 1), grid(256, 1))
        }

        fn linear(&self, x: &Buffer, layer: &Linear<Self>, rows: usize,
            act: Activation, residual: Option<&mut Buffer>, y: &mut Buffer) -> Result<()> {
            let (m, k, n) = (rows as u32, layer.input as u32, layer.output as u32);
            let dst = if layer.bias.is_some() { &self.product } else { &*y };
            let mm = if k % 32 == 0 { &self.mm } else { &self.conv1 };
            // ggml_metal_kargs_mul_mm, including the two trailing i16 ratios.
            self.dispatch(mm, [
                k, 1, k * 2, 0, k * n * 2, 0, k * n * 2, 0, 1, 0,
                4, 0, k * 4, 0, k * m * 4, 0, k * m * 4, 0, n, m, 0x10001, 0,
            ], [&layer.weight, x, dst], grid(rows.div_ceil(32), layer.output.div_ceil(64)), grid(128, 1))?;
            if let Some(bias) = &layer.bias {
                self.dispatch(&self.epilogue, [m * n, n, act as u32, residual.is_some() as u32],
                    [&self.product, bias, y], grid((rows * layer.output).div_ceil(256), 1), grid(256, 1))?;
            }
            Ok(())
        }

        fn position(&self, x: &mut Buffer, pe: &Buffer, p: Slice) -> Result<()> {
            self.dispatch(&self.positions, [(p.rows * WIDTH) as u32, (p.pos * WIDTH) as u32],
                [x, pe], grid(p.rows * WIDTH / 256, 1), grid(256, 1))
        }

        fn norm(&self, x: &Buffer, layer: &Norm<Self>, rows: usize, y: &mut Buffer) -> Result<()> {
            self.dispatch(&self.norm, [WIDTH as u32], [x, &layer.scale, &layer.bias, y],
                grid(rows, 1), grid(32, 1))
        }

        fn attend(&self, w: &mut Work<Self>, kv: Option<&mut Kv<Buffer>>, p: Slice) -> Result<()> {
            let kv = kv.unwrap_or(&mut w.local);
            self.dispatch(&self.append, [
                (p.rows * WIDTH) as u32, WIDTH as u32, HEAD as u32, kv.capacity as u32, p.pos as u32,
            ], [&w.k, &w.v, &kv.key, &kv.value], grid(p.rows * WIDTH / 256, 1), grid(256, 1))?;
            self.attention(&w.q, kv, p, &w.context)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_ai_loader::formats::gguf::GgufString;

    fn metadata() -> Vec<(&'static str, GgufValue)> {
        let mut filters = vec![0.0; MELS * BINS];
        for row in filters.chunks_exact_mut(BINS) {
            row[10] = 1.0;
        }
        vec![
            ("general.architecture", GgufValue::String(GgufString::new(b"whisper".to_vec()))),
            ("encoder_attention_heads", GgufValue::Uint32(16)),
            ("encoder_ffn_dim", GgufValue::Uint32(4096)),
            ("encoder_layers", GgufValue::Uint32(24)),
            ("d_model", GgufValue::Uint32(1024)),
            ("audio_pool_step", GgufValue::Uint32(5)),
            ("n_mel", GgufValue::Uint32(80)),
            ("n_fft", GgufValue::Uint32(201)),
            ("filters", GgufValue::Array(GgufArray::Float32(filters))),
        ]
    }

    fn frontend(fields: &[(&str, GgufValue)]) -> Result<Frontend> {
        Frontend::load(|key| fields.iter().find(|(k, _)| *k == key).map(|(_, v)| v))
    }

    #[test]
    fn gguf_metadata_and_ggml_extents() {
        let mut fields = metadata();
        assert_eq!(frontend(&fields).unwrap().pool, 5);
        for (i, (_, value)) in metadata().into_iter().enumerate() {
            fields[i].1 = GgufValue::Uint32(0);
            assert!(frontend(&fields).is_err());
            fields[i].1 = value;
        }
        for bad in [vec![1.0; 16079], vec![f32::NAN; 16080], vec![0.0; 16080]] {
            fields.last_mut().unwrap().1 = GgufValue::Array(GgufArray::Float32(bad));
            assert!(frontend(&fields).is_err());
        }
        let tensor = GgufTensorInfo {
            name: "encoder.conv1.weight".into(), tensor_type: TensorType::F16,
            dimensions: vec![3, 80, 1024], offset: 0, size_bytes: 3 * 80 * 1024 * 2,
        };
        assert!(check_tensor(&tensor, TensorType::F16, &[3, 80, 1024]).is_ok());
        assert!(check_tensor(&tensor, TensorType::F16, &[1024, 80, 3]).is_err());
        assert!(check_tensor(&tensor, TensorType::F32, &[3, 80, 1024]).is_err());
    }

    #[test]
    fn valid_mels_and_complete_pools_reuse_scratch() {
        let front = frontend(&metadata()).unwrap();
        let mut work = MelScratch::new();
        let sine: Vec<_> = (0..UNIT).map(|i|
            (std::f32::consts::TAU * i as f32 / 40.0).sin()).collect();
        let mut pool = Pool::new();
        let mut out = Vec::with_capacity(10 * EMBED);
        let frames = vec![1.0; MAX_ROWS * EMBED];
        let count = crate::test_alloc::measured(|| {
            for (len, mels, rows, tokens) in [(4000, 25, 13, 2), (8000, 50, 25, 5), (16000, 100, 50, 10)] {
                let p = Slice::new(len, 0, 0, false).unwrap();
                assert_eq!((p.mels, p.rows), (mels, rows));
                front.mel(&sine[..len], &[], p, &mut work);
                // Bin 10 of a unit sine through the 400-point periodic Hann
                // has magnitude 100, power 10^4 and normalized log-mel 2.
                assert!((work.mel[MELS * 2] - 2.0).abs() < 1e-5);
                pool.reset();
                pool.push(&frames[..rows * EMBED], front.pool, &mut out);
                assert_eq!(out.len(), tokens * EMBED);
                assert!(out.iter().all(|&x| x == 1.0));
            }
        });
        assert_eq!(count, 0);
    }

    #[test]
    fn project_each_frame_before_pooling() {
        let layer = |weight, bias| Linear::<Host> {
            weight: Matrix::Cpu(f32_to_f16_rn(weight).to_le_bytes().to_vec()),
            bias: Some(vec![bias]), input: 1, output: 1,
        };
        let first = layer(2.0, 1.0);
        let second = layer(-2.0, 0.5);
        let mut frames = vec![-3., -2., -1., 1., 3., 20.];
        let mut hidden = vec![0.; frames.len()];
        let mut pool = Pool { sum: vec![0.0], count: 0 };
        let mut out = Vec::with_capacity(1);
        let count = crate::test_alloc::measured(|| {
            project(&Host::Cpu, &first, &second, 6, &mut frames, &mut hidden).unwrap();
            pool.push(&frames, 5, &mut out);
        });
        assert_eq!(count, 0);
        assert_eq!(hidden, [0., 0., 0., 3., 7., 41.]);
        assert_eq!(out, [-3.5]);
        assert_eq!(pool.count, 1);
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn cuda_projection_matches_packed_f16_or_reports_unavailable() {
        if !makepad_ai_cuda::driver::is_available() {
            assert!(cuda::Cuda::new(8).is_err());
            return;
        }
        let packed: Vec<_> = [2., -1., 3., 4., 1., 0.].into_iter()
            .flat_map(|x| f32_to_f16_rn(x).to_le_bytes()).collect();
        let device = cuda::Cuda::new(8).unwrap();
        let w = device.weight(&packed).unwrap();
        let mut y = [0.; 6];
        device.matmul(&w, &[1., 2., -1., 3.], &mut y, 2, 3).unwrap();
        assert_eq!(y, [0., 11., 1., -5., 9., -1.]);
        eprintln!("CUDA audio projection verified on device");
    }

    #[test]
    fn convolution_overlap_preserves_partial_stride_and_fc_lookahead() {
        let a = Slice::new(4000, 0, 0, true).unwrap();
        let b = Slice::new(4000, a.rows, a.next_phase, true).unwrap();
        assert_eq!((a.rows, b.rows, b.next_phase), (13, 12, 0));
        assert_eq!(b.first + (b.skip * HOP) as isize, 160);
        let tiny = Slice::new(80, a.rows, a.next_phase, true).unwrap();
        assert_eq!((tiny.rows, tiny.next_phase), (0, 80));
        let a = Slice::new(16560, 0, 0, true).unwrap();
        let b = Slice::new(16000, a.rows, a.next_phase, true).unwrap();
        assert_eq!((a.mels, a.rows, b.mels, b.rows), (102, 50, 104, 50));
        assert_eq!((b.first, b.skip, b.next_phase), (-880, 2, -560));
        let input = vec![1., 10., 2., 20., 3., 30., 4., 40.];
        let mut cols = vec![0.; 6];
        Host::Cpu.unfold(&input, 4, 2, 2, b.skip, 1, &mut cols).unwrap();
        assert_eq!(cols, [2., 3., 4., 20., 30., 40.]);
        assert!(Slice::new(16560, 50, -560, true).is_err());
        assert!(Slice::new(0, 0, 0, false).is_err());
    }

    #[test]
    fn streaming_kv_is_bidirectional_inside_unit_and_reset_discards_history() {
        let d = Host::Cpu;
        let mut w = Work::new(&d).unwrap();
        let mut s = OmniAudioStreamState {
            cache: Cache::Host(vec![d.cache(4).unwrap()]),
            pos: 0, capacity: 4, phase: 0, tail: [0.; TAIL], pending: Pool::new(),
        };
        let values = [1.0, 3.0, 5.0];
        let mut out = Vec::with_capacity(EMBED);
        let pcm = [1.0; STRIDE * 2];
        let count = crate::test_alloc::measured(|| {
            for (i, &v) in values.iter().enumerate() {
                if i == 2 {
                    s.reset();
                    assert_eq!((s.position(), s.phase, s.pending.count), (0, 0, 0));
                    assert!(s.tail.iter().all(|&a| a == 0.0));
                }
                let p = Slice::new(pcm.len(), s.pos, s.phase, true).unwrap();
                w.v[..WIDTH].fill(v);
                w.v[WIDTH..2 * WIDTH].fill(v + 2.);
                let kv = match &mut s.cache {
                    Cache::Host(kv) => &mut kv[0],
                    #[cfg(target_os = "macos")]
                    Cache::Metal(_) => unreachable!(),
                };
                d.attend(&mut w, Some(kv), p).unwrap();
                // All-zero queries see the mean over the entire prefix and
                // both rows in this unit, including its second (future) row.
                let mean = [2.0, 3.0, 6.0][i];
                assert!(w.context[..2 * WIDTH].iter().all(|&x| x == mean));
                s.pending.push(&w.context[..EMBED], 5, &mut out);
                s.advance(&pcm, p);
                assert_eq!(s.position(), [2, 4, 2][i]);
            }
        });
        assert_eq!(count, 0);
    }
}
