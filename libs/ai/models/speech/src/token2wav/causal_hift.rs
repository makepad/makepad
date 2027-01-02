//! Streaming Causal HiFT, 50 Hz log-mel to 24 kHz. Each convolution keeps
//! just its own left context. The first F0 convolution and mel projection
//! instead read three and four future frames respectively.
#![forbid(unsafe_code)]

use super::{Device, Result, Weights, HIFT_LOOKAHEAD, MEL as BANDS};
use std::path::Path;

const HOP: usize = super::SAMPLES_PER_CODE / 2;
const FRAMES: usize = super::PACKET_SAMPLES / HOP;
const BINS: usize = 9;
const FFT: usize = 16;
const RATE: usize = HOP / 4;
const MAX_ROWS: usize = FRAMES * RATE + 1;
const PITCH_LAYERS: usize = 6;

// Offsets in a single working buffer, shared by the CPU and Metal schedules.
// The largest expanded input is the final 128-channel nearest upsample.
const MEL: usize = (MAX_ROWS + 16) * 128;
const SOURCE: usize = MEL + (FRAMES + HIFT_LOOKAHEAD) * BANDS;
const A: usize = SOURCE + MAX_ROWS * 18;
const B: usize = A + MAX_ROWS * 64;
const C: usize = B + MAX_ROWS * 64;
const D: usize = C + MAX_ROWS * 64;
const HISTORY: usize = D + MAX_ROWS * 64;

#[derive(Clone, Copy, Default)]
struct Conv {
    src: usize,
    dst: usize,
    skip: usize,
    add: usize,
    weight: usize,
    bias: usize,
    alpha: usize,
    history: usize,
    cin: usize,
    cout: usize,
    taps: usize,
    dilation: usize,
    stride: usize,
    repeat: usize,
    rate: usize,
    slope: f32,
    scale: f32,
    pitch: bool,
}
const _: () = assert!(size_of::<Conv>() <= 144 && !std::mem::needs_drop::<Conv>());

#[derive(Clone, Copy)]
struct Chunk {
    frames: usize,
    first: bool,
}

struct Span {
    src: usize,
    rows: usize,
    pad: usize,
    input_len: usize,
    advance: usize,
    reflect: usize,
}

const _: () = assert!(std::mem::size_of::<Conv>() <= 144 && !std::mem::needs_drop::<Conv>());

impl Conv {
    fn width(&self) -> usize {
        self.cin.next_multiple_of(8)
    }

    fn past(&self) -> usize {
        match self.src {
            MEL => 0,
            SOURCE => self.stride - 1,
            _ => (self.taps - 1) * self.dilation,
        }
    }

    fn span(&self, chunk: Chunk) -> Span {
        let n = chunk.frames * self.rate;
        // The extra centered STFT column occurs once per turn. Its mel
        // counterpart is one reflected row after the third upsampler.
        let first = chunk.first && self.rate == RATE;
        let reflect = usize::from(first && self.repeat > 1);
        let rows = n + usize::from(self.pitch || (first && reflect == 0));
        let skip = self.src == SOURCE && self.stride == 1 && !chunk.first;
        let input_rows = (rows - 1) * self.stride + (self.taps - 1) * self.dilation + 1;
        Span {
            src: self.src + usize::from(skip) * self.cin,
            rows,
            pad: self.past() * self.width(),
            input_len: input_rows * self.width(),
            // The final pitch is preview-only for the STFT right edge.
            advance: (rows - usize::from(self.pitch)) * self.stride * self.width(),
            reflect,
        }
    }
}

struct Plan<'a> {
    file: &'a Weights,
    data: Vec<f32>,
    layers: Vec<Conv>,
}

impl Plan<'_> {
    fn conv(&mut self, name: &str, src: usize, dst: usize, rate: usize,
        [taps, cin, cout]: [usize; 3]) -> Result<&mut Conv>
    {
        let dims = [taps, cin, cout];
        let shape = if name == "f0_predictor.classifier" { &dims[1..] } else { &dims[..] };
        let tensor = self.file.f32(&format!("{name}.weight"), shape)?;
        let weight = self.data.len();
        let width = cin.next_multiple_of(8);
        // GGUF keeps taps contiguous. Pack once as [output, tap, input]
        // for the shared matrix product, padding edge tiles on Metal.
        self.data.resize(weight + width * taps * cout.next_multiple_of(16), 0.);
        for o in 0..cout {
            for i in 0..cin {
                for k in 0..taps {
                    self.data[weight + (o * taps + k) * width + i] = tensor[(o * cin + i) * taps + k];
                }
            }
        }
        let bias = self.data.len();
        self.data.extend_from_slice(self.file.f32(&format!("{name}.bias"), &[cout])?);
        self.layers.push(Conv {
            src, dst, weight, bias, cin, cout, taps, rate,
            stride: 1, repeat: 1, dilation: 1, scale: 1., ..Conv::default()
        });
        Ok(self.layers.last_mut().unwrap())
    }

    // C/D are the two scratch rows of a residual branch. The source branch
    // feeds B, and each of the three parallel mel branches contributes to A.
    fn residual(&mut self, name: &str, rate: usize, channels: usize, taps: usize,
        branch: Option<usize>) -> Result<()>
    {
        let mut src = if branch.is_none() { C } else { B };
        for (pair, dilation) in [1, 3, 5].into_iter().enumerate() {
            let residual = src;
            for side in 1..=2 {
                let key = format!("{name}.activations{side}.{pair}.alpha");
                let alpha = self.data.len();
                self.data.extend_from_slice(self.file.f32(&key, &[channels])?);
                let last = pair == 2 && side == 2;
                let dst = if side == 1 { D } else if !last { C }
                    else if branch.is_none() { B } else { A };
                let conv = self.conv(&format!("{name}.convs{side}.{pair}"),
                    src, dst, rate, [taps, channels, channels])?;
                conv.alpha = alpha;
                if side == 1 {
                    conv.dilation = dilation;
                } else {
                    conv.skip = residual;
                }
                if last {
                    conv.add = match branch { None => B, Some(0) => 0, Some(_) => A };
                    if branch == Some(2) { conv.scale = 1. / 3.; }
                }
                src = dst;
            }
        }
        Ok(())
    }

    fn build(&mut self, slope: f32) -> Result<usize> {
        let mut src = MEL;
        for i in 0..5 {
            let dst = if i % 2 == 0 { A } else { B };
            let dims = if i == 0 { [HIFT_LOOKAHEAD, BANDS, 512] } else { [3, 512, 512] };
            self.conv(&format!("f0_predictor.condnet.{}", 2 * i), src, dst, 1, dims)?.pitch = true;
            src = dst;
        }
        self.conv("f0_predictor.classifier", src, B, 1, [1, 512, 1])?.pitch = true;
        self.conv("conv_pre", MEL, A, 1, [HIFT_LOOKAHEAD + 1, BANDS, 512])?;
        let mut rate = 1;
        for (i, factor) in [8, 5, 3].into_iter().enumerate() {
            rate *= factor;
            let c = 256 >> i;
            let up = self.conv(&format!("ups.{i}"), A, B, rate, [[16, 11, 7][i], 2 * c, c])?;
            up.repeat = factor;
            up.slope = slope;
            let stride = RATE / rate;
            let taps = if stride == 1 { 1 } else { stride * 2 };
            self.conv(&format!("source_downs.{i}"), SOURCE, C, rate, [taps, 18, c])?.stride = stride;
            self.residual(&format!("source_resblocks.{i}"), rate, c, [7, 7, 11][i], None)?;
            for (j, k) in [3, 7, 11].into_iter().enumerate() {
                self.residual(&format!("resblocks.{}", i * 3 + j), rate, c, k, Some(j))?;
            }
        }
        self.conv("conv_post", A, B, RATE, [7, 64, 18])?.slope = 0.01;
        let mut end = HISTORY;
        for layer in &mut self.layers {
            layer.history = end;
            end += layer.past() * layer.width();
        }
        Ok(end)
    }
}

struct Cpu {
    data: Box<[f32]>,
    work: Vec<f32>,
    columns: Vec<f32>,
    product: Vec<f32>,
}

impl Cpu {
    fn new(data: Vec<f32>, size: usize, layers: &[Conv]) -> Self {
        let max_columns = layers.iter().map(|l| {
            let span = l.span(Chunk { frames: FRAMES, first: true });
            span.rows * l.taps * l.width()
        }).max().unwrap_or_default();
        Self {
            data: data.into_boxed_slice(),
            work: vec![0.; size],
            columns: vec![0.; max_columns],
            product: vec![0.; MAX_ROWS * 64],
        }
    }

    fn apply(&mut self, l: Conv, chunk: Chunk) -> Result<()> {
        let s = l.span(chunk);
        let x = &mut self.work;
        x.copy_within(l.history..l.history + s.pad, 0);
        let width = l.width();
        for row in 0..(s.input_len - s.pad) / width {
            let input = s.src + row / l.repeat * l.cin;
            let at = s.pad + row * width;
            for i in 0..l.cin {
                let v = x[input + i];
                x[at + i] = if l.alpha != 0 {
                    let a = self.data[l.alpha + i];
                    let sine = (a * v).sin();
                    v + sine * sine / (a + 1e-9)
                } else if l.slope != 0. && v < 0. {
                    v * l.slope
                } else {
                    v
                };
            }
            x[at + l.cin..at + width].fill(0.);
        }
        x.copy_within(s.advance..s.advance + s.pad, l.history);
        let k = l.taps * width;
        let columns = &mut self.columns[..s.rows * k];
        for (t, column) in columns.chunks_exact_mut(k).enumerate() {
            for (tap, lane) in column.chunks_exact_mut(width).enumerate() {
                let at = (t * l.stride + tap * l.dilation) * width;
                lane.copy_from_slice(&x[at..at + width]);
            }
        }
        let weights = &self.data[l.weight..l.weight + l.cout * k];
        let product = &mut self.product[..s.rows * l.cout];
        super::matmul(columns, weights, product, s.rows, k, l.cout)?;
        for (i, &v) in product.iter().enumerate() {
            let mut y = v + self.data[l.bias + i % l.cout];
            if l.pitch && l.cout > 1 && y < 0. { y = y.exp_m1(); }
            if l.skip != 0 { y += x[l.skip + i]; }
            if l.add != 0 { y += x[l.add + i]; }
            x[l.dst + s.reflect * l.cout + i] = y * l.scale;
        }
        if s.reflect != 0 {
            x.copy_within(l.dst + 2 * l.cout..l.dst + 3 * l.cout, l.dst);
        }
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

    // The convolutions gather directly from the dilated input. One SIMD
    // group computes a 16x16 tile. The padded lanes never reach the output.
    const SHADERS: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct Params {
    uint src, dst, skip, add, weight, bias, alpha, history;
    uint cin, cout, taps, dilation, stride, repeat, width, elu;
    uint rows, pad, input_len, advance, reflect, first, workers;
    float slope, scale;
};

kernel void hift_prepare(constant Params &p [[buffer(0)]], device float *x [[buffer(1)]],
    device const float *w [[buffer(2)]], uint idx [[thread_position_in_grid]])
{
    if (idx >= p.input_len) return;
    if (idx < p.pad) {
        x[idx] = p.first ? 0.f : x[p.history + idx];
        return;
    }
    uint c = idx % p.width;
    if (c >= p.cin) { x[idx] = 0.f; return; }
    uint row = (idx - p.pad) / p.width / p.repeat;
    float v = x[p.src + row * p.cin + c];
    if (p.alpha) {
        float a = w[p.alpha + c], s = fast::sin(v * a);
        v += s * s / (a + 1e-9f);
    } else if (p.slope != 0.f && v < 0.f) {
        v *= p.slope;
    }
    x[idx] = v;
}

kernel void hift_conv(constant Params &p [[buffer(0)]], device float *x [[buffer(1)]],
    device const float *w [[buffer(2)]], uint2 g [[threadgroup_position_in_grid]],
    uint lane [[thread_index_in_threadgroup]])
{
    uint id = ((g.y * ((p.cout + 15) / 16) + g.x) * 32) + lane;
    for (uint i = id; i < p.pad; i += p.workers) x[p.history + i] = x[p.advance + i];
    const uint t = g.y * 16, o = g.x * 16;
    uint pitch = p.stride * p.width, k = p.taps * p.width;
    simdgroup_float8x8 c00 = make_filled_simdgroup_matrix<float, 8>(0.f);
    simdgroup_float8x8 c01 = c00, c10 = c00, c11 = c00;
    for (uint tap = 0; tap < p.taps; ++tap) {
        device const float *lhs = x + t * pitch + tap * p.dilation * p.width;
        device const float *rhs = w + p.weight + o * k + tap * p.width;
        for (uint i = 0; i < p.width; i += 8) {
            simdgroup_float8x8 a, b, d, e;
            simdgroup_load(a, lhs + i, pitch);
            simdgroup_load(b, lhs + i + 8 * pitch, pitch);
            simdgroup_load(d, rhs + i, k, 0, true);
            simdgroup_load(e, rhs + i + 8 * k, k, 0, true);
            simdgroup_multiply_accumulate(c00, a, d, c00);
            simdgroup_multiply_accumulate(c01, a, e, c01);
            simdgroup_multiply_accumulate(c10, b, d, c10);
            simdgroup_multiply_accumulate(c11, b, e, c11);
        }
    }
    threadgroup float tile[256];
    simdgroup_store(c00, tile, 16);
    simdgroup_store(c01, tile + 8, 16);
    simdgroup_store(c10, tile + 128, 16);
    simdgroup_store(c11, tile + 136, 16);
    simdgroup_barrier(mem_flags::mem_threadgroup);
    for (uint i = lane; i < 256; i += 32) {
        uint r = t + i / 16, c = o + i % 16;
        if (r >= p.rows || c >= p.cout) continue;
        uint j = r * p.cout + c;
        float v = tile[i] + w[p.bias + c];
        if (p.elu && v < 0.f) v = exp(v) - 1.f;
        if (p.skip) v += x[p.skip + j];
        if (p.add) v += x[p.add + j];
        x[p.dst + p.reflect * p.cout + j] = v * p.scale;
        if (p.reflect && r == 1) x[p.dst + c] = v * p.scale;
    }
}
"#;

    pub(super) struct Metal {
        runtime: MetalRuntime,
        prepare: MetalPipeline,
        conv: MetalPipeline,
        work: MetalBuffer,
        weights: MetalBuffer,
    }

    impl Metal {
        pub(super) fn new(runtime: MetalRuntime, data: &[f32], size: usize) -> Result<Self> {
            let pipelines = runtime.compile_msl_pipelines(SHADERS, &["hift_prepare", "hift_conv"])?;
            Ok(Self {
                prepare: pipelines["hift_prepare"].clone(),
                conv: pipelines["hift_conv"].clone(),
                work: runtime.create_buffer(size * 4, Shared)?,
                weights: runtime.create_buffer_with_bytes(bytes(data), Shared)?,
                runtime,
            })
        }

        fn encode(&self, layers: &[Conv], chunk: Chunk) -> Result<()> {
            let bindings = [
                MetalBufferBindingRef { index: 1, buffer: &self.work, offset_bytes: 0 },
                MetalBufferBindingRef { index: 2, buffer: &self.weights, offset_bytes: 0 },
            ];
            let size = |w: usize, h: usize| MetalSize { width: w as u64, height: h as u64, depth: 1 };
            for l in layers {
                let s = l.span(chunk);
                let (gx, gy) = (l.cout.div_ceil(16), s.rows.div_ceil(16));
                let params = [
                    s.src, l.dst, l.skip, l.add, l.weight, l.bias, l.alpha, l.history,
                    l.cin, l.cout, l.taps, l.dilation, l.stride, l.repeat, l.width(),
                    usize::from(l.pitch && l.cout > 1),
                    s.rows, s.pad, s.input_len, s.advance, s.reflect, usize::from(chunk.first),
                    gx * gy * 32, l.slope.to_bits() as usize, l.scale.to_bits() as usize,
                ].map(|v| (v as u32).to_ne_bytes());
                let args = params.as_flattened();
                self.runtime.dispatch_compute(&self.prepare, args, &bindings, &[],
                    size(s.input_len.div_ceil(256), 1), size(256, 1))?;
                self.runtime.memory_barrier_buffers()?;
                self.runtime.dispatch_compute(&self.conv, args, &bindings, &[],
                    size(gx, gy), size(32, 1))?;
                self.runtime.memory_barrier_buffers()?;
            }
            Ok(())
        }

        pub(super) fn run(&self, layers: &[Conv], chunk: Chunk, at: usize, input: &[f32],
            out: &mut [f32]) -> Result<()>
        {
            self.runtime.write_buffer(&self.work, at * 4, bytes(input))?;
            self.runtime.begin_command_batch()?;
            if let Err(e) = self.encode(layers, chunk) {
                self.runtime.discard_command_batch()?;
                return Err(e);
            }
            self.runtime.end_command_batch()?;
            self.runtime.with_readable_buffer_range(&self.work, B * 4, out.len() * 4, |buf| {
                for (value, word) in out.iter_mut().zip(buf.chunks_exact(4)) {
                    *value = f32::from_ne_bytes([word[0], word[1], word[2], word[3]]);
                }
                Ok(())
            })
        }
    }
}

enum Engine {
    Cpu(Cpu),
    #[cfg(target_os = "macos")]
    Metal(metal::Metal),
}

impl Engine {
    fn run(&mut self, layers: &[Conv], chunk: Chunk, at: usize, input: &[f32],
        out: &mut [f32]) -> Result<()>
    {
        match self {
            Self::Cpu(cpu) => {
                if chunk.first && at == MEL { cpu.work[HISTORY..].fill(0.); }
                cpu.work[at..at + input.len()].copy_from_slice(input);
                for &layer in layers { cpu.apply(layer, chunk)?; }
                out.copy_from_slice(&cpu.work[B..B + out.len()]);
                Ok(())
            }
            #[cfg(target_os = "macos")]
            Self::Metal(gpu) => gpu.run(layers, chunk, at, input, out),
        }
    }
}

struct Source {
    mix: [f32; BINS],
    bias: f32,
    alpha: f32,
    threshold: f32,
    voiced_noise: f32,
    unvoiced_noise: f32,
}

impl Source {
    fn new(mix: [f32; BINS], bias: f32, alpha: f32, sigma: f32, threshold: f32) -> Self {
        // Independent Gaussian perturbations pass through a scalar linear
        // projection. Draw its equivalent single normal before the tanh.
        let norm = mix.iter().map(|x| x * x).sum::<f32>().sqrt();
        Self { mix, bias, alpha, threshold, voiced_noise: sigma * norm, unvoiced_noise: alpha * norm / 3. }
    }
}

#[derive(Clone, Copy)]
struct Oscillator {
    phase: f64,
    rng: u32,
    spare: Option<f32>,
}

impl Default for Oscillator {
    fn default() -> Self {
        Self { phase: 0., rng: 0x78a45c17, spare: None }
    }
}

impl Oscillator {
    fn uniform(&mut self) -> f32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        (self.rng as f32 + 1.) * (1. / 4294967296.)
    }

    fn normal(&mut self) -> f32 {
        if let Some(sample) = self.spare.take() { return sample; }
        let radius = (-2. * self.uniform().ln()).sqrt();
        let (s, c) = (self.uniform() * std::f32::consts::TAU).sin_cos();
        self.spare = Some(c * radius);
        s * radius
    }

    fn excite(&mut self, source: &Source, f0: f32, out: &mut [f32]) {
        let voiced = f0 > source.threshold;
        let noise = if voiced { source.voiced_noise } else { source.unvoiced_noise };
        for sample in out {
            self.phase = (self.phase + f0 as f64 / super::SAMPLE_RATE as f64).fract();
            let mut v = source.bias + noise * self.normal();
            if voiced {
                let (sine, cosine) = (self.phase as f32 * std::f32::consts::TAU).sin_cos();
                let (mut prev, mut current) = (0., sine);
                for &weight in &source.mix {
                    v += source.alpha * weight * current;
                    (prev, current) = (current, 2. * cosine * current - prev);
                }
            }
            *sample = v.tanh();
        }
    }
}

#[derive(Default)]
struct Stream {
    started: bool,
    oscillator: Oscillator,
    source_tail: [f32; FFT / 2],
    overlap: [f32; FFT],
    envelope: [f32; FFT],
}

struct Transform {
    cos: [[f32; FFT]; BINS],
    sin: [[f32; FFT]; BINS],
    power: [f32; FFT],
}

impl Transform {
    fn new() -> Self {
        let mut x = Self { cos: [[0.; FFT]; BINS], sin: [[0.; FFT]; BINS], power: [0.; FFT] };
        for i in 0..FFT {
            let angle = std::f64::consts::TAU * i as f64 / FFT as f64;
            let hann = (0.5 - 0.5 * angle.cos()) as f32;
            x.power[i] = hann * hann;
            for k in 0..BINS {
                let (s, c) = (angle * k as f64).sin_cos();
                x.cos[k][i] = hann * c as f32;
                x.sin[k][i] = hann * s as f32;
            }
        }
        x
    }

    fn analyze(&self, stream: &mut Stream, source: &Source, pitch: &[f32],
        signal: &mut [f32], spectrum: &mut [f32])
    {
        let n = (pitch.len() - 1) * HOP;
        let half = FFT / 2;
        for (&f0, frame) in pitch.iter().zip(signal[half..half + n].chunks_exact_mut(HOP)) {
            stream.oscillator.excite(source, f0.abs(), frame);
        }
        if stream.started {
            signal[..half].copy_from_slice(&stream.source_tail);
        } else {
            for i in 0..half { signal[i] = signal[FFT - i]; }
        }
        stream.source_tail.copy_from_slice(&signal[n..n + half]);
        // Advance a copy for the centered final STFT window. The next
        // packet owns those samples, including the corresponding RNG state.
        let mut preview = stream.oscillator;
        preview.excite(source, pitch[pitch.len() - 1].abs(), &mut signal[n + half..n + FFT]);
        for (frame, bins) in signal[..n + FFT].windows(FFT).step_by(4).zip(spectrum.chunks_exact_mut(18)) {
            for k in 0..BINS {
                let (mut re, mut im) = (0., 0.);
                for (i, &v) in frame.iter().enumerate() {
                    re += self.cos[k][i] * v;
                    im -= self.sin[k][i] * v;
                }
                bins[k] = re;
                bins[BINS + k] = im;
            }
        }
    }

    fn synthesize(&self, stream: &mut Stream, spectrum: &[f32], limit: f32,
        pcm: &mut [f32]) -> Result<()>
    {
        let mut pos = 0;
        for (t, bins) in spectrum.chunks_exact(18).enumerate() {
            for k in 0..BINS {
                let magnitude = bins[k].exp().min(100.);
                let scale = if k == 0 || k == BINS - 1 { 1. } else { 2. };
                let (s, c) = bins[BINS + k].sin().sin_cos();
                let v = magnitude * scale / FFT as f32;
                for i in 0..FFT {
                    stream.overlap[i] += v * (self.cos[k][i] * c - self.sin[k][i] * s);
                }
            }
            for i in 0..FFT { stream.envelope[i] += self.power[i]; }
            // The centered inverse discards eight samples at the start.
            // Keep a hop of silence for the four-sample streaming delay.
            if !stream.started && t == 1 {
                pcm[..4].fill(0.);
                pos = 4;
            } else if stream.started || t > 1 {
                for i in 0..4 {
                    let sample = stream.overlap[i] / stream.envelope[i];
                    if !sample.is_finite() { return Err("non-finite HiFT output".into()); }
                    pcm[pos] = sample.clamp(-limit, limit);
                    pos += 1;
                }
            }
            for tail in [&mut stream.overlap, &mut stream.envelope] {
                tail.copy_within(4.., 0);
                tail[FFT - 4..].fill(0.);
            }
        }
        debug_assert_eq!(pos, pcm.len());
        stream.started = true;
        Ok(())
    }
}

pub(super) struct HiFt {
    engine: Engine,
    layers: Vec<Conv>,
    transform: Transform,
    source: Source,
    limit: f32,
    stream: Stream,
    signal: Vec<f32>,
    spectrum: Vec<f32>,
    decoded: Vec<f32>,
}

impl HiFt {
    pub(super) fn load(root: &Path, device: &Device) -> Result<Self> {
        let file = Weights::open(&root.join(super::HIFT), "causal_hift")?;
        let limit = file.scalar("causal_hift.audio_limit")?;
        if !(0. < limit && limit <= 1.) { return Err("invalid HiFT audio limit".into()); }
        let mut mix = [0.; BINS];
        mix.copy_from_slice(file.f32("m_source.l_linear.weight", &[BINS, 1])?);
        let source = Source::new(
            mix, file.f32("m_source.l_linear.bias", &[1])?[0],
            file.scalar("causal_hift.nsf_alpha")?, file.scalar("causal_hift.nsf_sigma")?,
            file.scalar("causal_hift.nsf_voiced_threshold")?,
        );
        let mut plan = Plan {
            file: &file, data: Vec::with_capacity(file.bytes().len() / 4), layers: Vec::new(),
        };
        let size = plan.build(file.scalar("causal_hift.lrelu_slope")?)?;
        let Plan { data, layers, .. } = plan;
        drop(file);
        let engine = match device {
            #[cfg(target_os = "macos")]
            Device::Metal(rt) => Engine::Metal(metal::Metal::new(rt.clone(), &data, size)?),
            Device::Cpu => Engine::Cpu(Cpu::new(data, size, &layers)),
        };
        Ok(Self {
            engine, layers, source, limit,
            transform: Transform::new(), stream: Stream::default(),
            signal: vec![0.; FRAMES * HOP + FFT], spectrum: vec![0.; MAX_ROWS * 18],
            decoded: vec![0.; MAX_ROWS * 18],
        })
    }

    pub(super) fn reset(&mut self) {
        self.stream = Stream::default();
    }

    pub(super) fn synthesize(&mut self, mel: &[f32], pcm: &mut [f32]) -> Result<()> {
        let frames = pcm.len() / HOP;
        if !(1..=FRAMES).contains(&frames) || pcm.len() != frames * HOP
            || mel.len() != (frames + HIFT_LOOKAHEAD) * BANDS
        {
            return Err("HiFT requires 480 samples per 80-bin frame and 4 future frames".into());
        }
        let chunk = Chunk { frames, first: !self.stream.started };
        let mut pitch = [0.; FRAMES + 1];
        let f0 = &mut pitch[..frames + 1];
        self.engine.run(&self.layers[..PITCH_LAYERS], chunk, MEL, mel, f0)?;
        if !f0.iter().all(|v| v.is_finite()) { return Err("non-finite HiFT pitch".into()); }
        let spectrum = &mut self.spectrum[..(frames * RATE + 1) * 18];
        self.transform.analyze(&mut self.stream, &self.source, f0, &mut self.signal, spectrum);
        let decoded = &mut self.decoded[..(frames * RATE + usize::from(chunk.first)) * 18];
        self.engine.run(&self.layers[PITCH_LAYERS..], chunk, SOURCE, spectrum, decoded)?;
        if !decoded.iter().all(|v| v.is_finite()) { return Err("non-finite HiFT spectrum".into()); }
        self.transform.synthesize(&mut self.stream, decoded, self.limit, pcm)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    // Narrow deterministic filters exercise the pitch preview, source STFT,
    // strided and dilated histories, reflected upsample and overlap-add.
    pub(in super::super) fn miniature() -> HiFt {
        let mut data = vec![0.];
        let mut end = HISTORY;
        let mut layers = Vec::new();
        let mut layer = |src, dst, [taps, cin, cout]: [usize; 3], rate, stride, repeat, dilation, add| {
            let mut l = Conv {
                src, dst, taps, cin, cout, rate, stride, repeat, dilation, add,
                history: end, weight: data.len(), scale: 1., pitch: rate == 1, ..Conv::default()
            };
            end += l.past() * l.width();
            data.resize(l.weight + cout * taps * l.width(), 0.);
            for i in 0..cout {
                let start = l.weight + i * taps * l.width() + i % cin;
                data[start] = 0.25;
                data[start + (taps - 1) * l.width()] += 0.75;
            }
            l.bias = data.len();
            data.resize(l.bias + cout, 0.);
            if cout == 18 {
                for (i, b) in data[l.bias..l.bias + BINS].iter_mut().enumerate() {
                    *b = -2. - i as f32 * 0.2;
                }
            }
            layers.push(l);
        };
        layer(MEL, A, [4, 80, 8], 1, 1, 1, 1, 0);
        for _ in 0..2 {
            layer(A, B, [3, 8, 8], 1, 1, 1, 1, 0);
            layer(B, A, [3, 8, 8], 1, 1, 1, 1, 0);
        }
        layer(A, B, [1, 8, 1], 1, 1, 1, 1, 0);
        layer(SOURCE, C, [30, 18, 8], 8, 15, 1, 1, 0);
        layer(C, A, [11, 8, 8], 8, 1, 1, 5, 0);
        layer(A, B, [16, 8, 8], RATE, 1, 15, 1, 0);
        layer(SOURCE, C, [1, 18, 8], RATE, 1, 1, 1, B);
        layer(C, B, [7, 8, 18], RATE, 1, 1, 1, 0);
        HiFt {
            engine: Engine::Cpu(Cpu::new(data, end, &layers)), layers,
            transform: Transform::new(), stream: Stream::default(),
            source: Source::new([0.11; BINS], 0., 0.1, 0.003, 10.), limit: 0.99,
            signal: vec![0.; FRAMES * HOP + FFT], spectrum: vec![0.; MAX_ROWS * 18],
            decoded: vec![0.; MAX_ROWS * 18],
        }
    }

    #[test]
    fn ten_streamed_chunks_match_one_pass_without_allocating() {
        let mut hift = miniature();
        let mut mel = [0.; (FRAMES + 4) * 80];
        for (i, frame) in mel.chunks_exact_mut(80).enumerate() {
            frame[0] = 120. + (i % 5) as f32 * 14.;
        }
        let mut full = [0.; FRAMES * HOP];
        let mut streamed = [0.; FRAMES * HOP];
        hift.synthesize(&mel, &mut full).unwrap();
        hift.reset();
        let mut pos = 0;
        let allocs = crate::test_alloc::measured(|| {
            for n in [1, 2, 1, 2, 2, 2, 1, 1, 2, 2] {
                hift.synthesize(&mel[pos * 80..(pos + n + 4) * 80],
                    &mut streamed[pos * HOP..(pos + n) * HOP]).unwrap();
                pos += n;
            }
        });
        assert_eq!(allocs, 0);
        assert_eq!(pos, FRAMES);
        assert!(streamed.iter().any(|v| v.abs() > 1e-5));
        for (i, (&a, &b)) in full.iter().zip(&streamed).enumerate() {
            assert!(b.is_finite() && b.abs() < 0.99);
            assert!((a - b).abs() < 1e-4, "sample {i} differed: {a} versus {b}");
        }
    }
}
