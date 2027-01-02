//! ACE Music V1 Flash audio decoder: the EAR-VAE2 `SpecDecoder` (latents to a
//! complex spectrum per stereo side) followed by a centered 4096-point Hann
//! iSTFT, 48 kHz stereo, 1920 samples per latent frame.
//!
//! The network runs twice over one weight description: [`CpuSpecNetwork`] is
//! the direct f32 reference, [`GraphSpecNetwork`] the ggml graph for Metal and
//! CUDA. The graph has no transposed convolution: every 2D convolution is one
//! `Im2col` and one `MulMat` whose rows produce several neighbouring output
//! samples ("phases") per column, see [`Axis`].
//!
//! Layouts: latents are `[frames][channels]`; graph activations are ggml
//! `[freq, time, channels]`; a spectrum is `[re|im][time][2048 bins]`.

use crate::backend::{metal, BufferStorageMode, DeviceGraphSession, DeviceRuntime, GraphDevice};
use crate::yue2_graph::{arena_context, bytes_f32, leaf, padded, read_output, write_metal_tensor};
use crate::{DiffusionError, Result};
use makepad_ai_llm::{BufferUsage, Context, Graph, Op, ScaleMode, TensorDesc, TensorId, TensorLayout, TensorType};
use makepad_ai_loader::quant::f32_to_f16_rn;
use makepad_ai_loader::{MlxDType, MlxSafetensorsHeader};
use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;

pub const FLASH_SAMPLE_RATE: u32 = 48_000;
pub const FLASH_SAMPLES_PER_LATENT: usize = 1920;
pub const FLASH_FFT_SIZE: usize = 4096;
pub const FLASH_HOP: usize = 480;
/// The network predicts bins `0..2048`; the Nyquist bin is zero.
pub const FLASH_BINS: usize = FLASH_FFT_SIZE / 2;
pub const FLASH_CHUNKS: ChunkPlan = ChunkPlan { chunk: 128, overlap: 32 };

const STFT_PER_LATENT: usize = FLASH_SAMPLES_PER_LATENT / FLASH_HOP;
const START_BINS: usize = 8;
const A: BufferUsage = BufferUsage::Activations;
/// Blocks of the stream that run over the whole chunk. The rest keep the time
/// rate and hold the large activations, so they run in time windows.
const HEAD_BLOCKS: usize = 3;
/// Spectrum frames the tail sees to each side: two 3-tap convolutions in each
/// of its four blocks and the 7-tap output convolution.
const TAIL_REACH: usize = 4 * 2 + 3;

/// How far the graph divides its work; results do not depend on it.
#[derive(Clone, Copy, Debug)]
struct Limits {
    /// Bound on one `Im2col` result, padding included; wider convolutions run
    /// in time strips, of one column at the least.
    im2col_bytes: usize,
    /// Frames of one tail window, even and above `2 * TAIL_REACH`. The default
    /// covers the 512 frames of a full chunk in three windows.
    tail_window: usize,
}

const LIMITS: Limits = Limits { im2col_bytes: 256 << 20, tail_window: 186 };

type IrResult<T> = std::result::Result<T, String>;

// ---------------------------------------------------------------------------
// Architecture and weights
// ---------------------------------------------------------------------------

/// One axis of a convolution as `Im2col` taps and output phases.
///
/// Column `j` reads the inputs `j * stride - pad ..` (`taps` of them) and
/// produces the consecutive outputs `j * phases - crop + phase`.
/// - `Conv { fold }` is a same-padded convolution. `fold` output samples share
///   a column, so the column scratch shrinks by nearly `fold`.
/// - `Flipped { fold }` is the same with a 3-tap kernel stored back to front:
///   a transposed convolution of stride 1.
/// - `Up { stride }` is a transposed convolution of even stride, kernel
///   `2 * stride` and padding `stride / 2`. Each output has two input taps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Axis {
    Conv { kernel: usize, fold: usize },
    Flipped { fold: usize },
    Up { stride: usize },
}

impl Axis {
    fn kernel(self) -> usize {
        match self {
            Axis::Conv { kernel, .. } => kernel,
            Axis::Flipped { .. } => 3,
            Axis::Up { stride } => 2 * stride,
        }
    }

    /// Input step from one column to the next.
    fn stride(self) -> usize {
        match self {
            Axis::Conv { fold, .. } | Axis::Flipped { fold } => fold,
            Axis::Up { .. } => 1,
        }
    }

    fn taps(self) -> usize {
        match self {
            Axis::Conv { .. } | Axis::Flipped { .. } => self.kernel() + self.stride() - 1,
            Axis::Up { .. } => 2,
        }
    }

    fn pad(self) -> usize {
        match self {
            Axis::Conv { kernel, .. } => kernel / 2,
            Axis::Flipped { .. } | Axis::Up { .. } => 1,
        }
    }

    fn phases(self) -> usize {
        match self {
            Axis::Conv { fold, .. } | Axis::Flipped { fold } => fold,
            Axis::Up { stride } => stride,
        }
    }

    /// Outputs dropped at both ends.
    fn crop(self) -> usize {
        match self {
            Axis::Conv { .. } | Axis::Flipped { .. } => 0,
            Axis::Up { stride } => stride / 2,
        }
    }

    /// `len` must be a multiple of the fold.
    fn columns(self, len: usize) -> usize {
        debug_assert_eq!(len % self.stride(), 0);
        (len + 2 * self.pad() - self.taps()) / self.stride() + 1
    }

    fn output(self, len: usize) -> usize {
        self.columns(len) * self.phases() - 2 * self.crop()
    }

    /// Kernel index that weighs `tap` for output `phase`, if any.
    fn kernel_index(self, tap: usize, phase: usize) -> Option<usize> {
        let folded = tap.checked_sub(phase).filter(|&k| k < self.kernel());
        match self {
            Axis::Conv { .. } => folded,
            Axis::Flipped { .. } => folded.map(|k| 2 - k),
            Axis::Up { stride } => Some(phase + stride * (1 - tap)),
        }
    }
}

/// One `Im2col` over part of the time axis.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Strip {
    /// Columns the strip contributes.
    cols: Range<usize>,
    /// Input rows it reads, padded by `pad` at both ends.
    rows: Range<usize>,
    pad: usize,
    /// Columns before `cols` that see padding in place of input.
    skip: usize,
    /// Every column `Im2col` writes, the unused ones at both ends included.
    written: usize,
}

impl Axis {
    fn strip(self, len: usize, cols: Range<usize>) -> Strip {
        // Input rows of the strip, in coordinates that start `pad` early.
        let (lo, hi) = (cols.start * self.stride(), (cols.end - 1) * self.stride() + self.taps());
        // `Im2col` pads both ends alike: a strip at a true edge keeps the
        // padding and skips the columns that see it on the wrong side.
        let (rows, pad, skip) = if lo >= self.pad() && hi - self.pad() <= len {
            (lo - self.pad()..hi - self.pad(), 0, 0)
        } else {
            let first = lo.saturating_sub(self.pad()) / self.stride();
            (first * self.stride()..(hi - self.pad()).min(len), self.pad(), cols.start - first)
        };
        let written = (rows.len() + 2 * pad - self.taps()) / self.stride() + 1;
        Strip { cols, rows, pad, skip, written }
    }

    /// The fewest equal strips that each write at most `limit` columns, or
    /// strips of a single column if none do.
    fn strips(self, len: usize, limit: usize) -> Vec<Strip> {
        let cols = self.columns(len);
        let mut count = cols.div_ceil(limit.max(1));
        loop {
            let step = cols.div_ceil(count);
            let strips: Vec<_> = (0..cols).step_by(step).map(|start| self.strip(len, start..(start + step).min(cols))).collect();
            if step == 1 || strips.iter().all(|strip| strip.written <= limit) {
                return strips;
            }
            count += 1;
        }
    }
}

/// A 2D convolution, `[time, freq]`.
#[derive(Clone, Copy, Debug)]
struct Conv2 {
    input: usize,
    output: usize,
    axes: [Axis; 2],
}

impl Conv2 {
    fn column_len(&self) -> usize {
        self.input * self.axes[0].taps() * self.axes[1].taps()
    }

    fn phases(&self) -> usize {
        self.axes[0].phases() * self.axes[1].phases()
    }

    /// GEMM rows from the stored `[out, kernel_t, kernel_f, in]` weight. Row
    /// `channel + output * (phase_f + phases_f * phase_t)`, each row in
    /// `Im2col` order `[in][tap_t][tap_f]`.
    fn pack(&self, weight: &[f32]) -> Vec<f32> {
        let [t, f] = self.axes;
        let row_len = self.column_len();
        let mut packed = vec![0.0; row_len * self.output * self.phases()];
        for (row, out) in packed.chunks_exact_mut(row_len).enumerate() {
            let channel = row % self.output;
            let phase = row / self.output;
            let (phase_t, phase_f) = (phase / f.phases(), phase % f.phases());
            for tap_t in 0..t.taps() {
                let Some(kt) = t.kernel_index(tap_t, phase_t) else { continue };
                for tap_f in 0..f.taps() {
                    let Some(kf) = f.kernel_index(tap_f, phase_f) else { continue };
                    let base = ((channel * t.kernel() + kt) * f.kernel() + kf) * self.input;
                    let tap = tap_t * f.taps() + tap_f;
                    for (i, &w) in weight[base..base + self.input].iter().enumerate() {
                        out[i * t.taps() * f.taps() + tap] = w;
                    }
                }
            }
        }
        packed
    }
}

#[derive(Clone, Copy, Debug)]
enum WeightKind {
    /// Bias, alpha or inverse beta: always f32.
    Vector,
    /// `[out, in]`, already a GEMM operand.
    Pointwise,
    Conv(Conv2),
}

#[derive(Clone, Debug)]
pub(crate) struct WeightSpec {
    name: String,
    shape: Vec<usize>,
    kind: WeightKind,
}

/// One residual upsampling block.
struct Block {
    name: String,
    input: usize,
    output: usize,
    /// `[time, freq]`.
    stride: [usize; 2],
    /// Fold of the residual convolution, `[time, freq]`. `Im2col` costs far
    /// more than the GEMM behind it, so the wide late blocks trade columns
    /// for rows; the early ones have few columns and most of the weights.
    fold: [usize; 2],
    /// Input frequency bins, also the length of its snake parameters.
    bins: usize,
}

impl Block {
    fn conv(&self) -> Conv2 {
        Conv2 { input: self.input, output: self.output, axes: self.fold.map(|fold| Axis::Conv { kernel: 3, fold }) }
    }

    fn up(&self) -> Conv2 {
        Conv2 { input: self.output, output: self.output, axes: [0, 1].map(|axis| match self.stride[axis] {
            // Only time keeps its rate anywhere but in the pre-split block.
            1 => Axis::Flipped { fold: if axis == 0 { self.fold[0] } else { 1 } },
            stride => Axis::Up { stride },
        }) }
    }
}

/// Sizes that the checkpoint fixes; everything else is the architecture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpecDecoderShape {
    pub width: usize,
    pub latent_channels: usize,
}

impl SpecDecoderShape {
    fn bottleneck(&self) -> usize {
        8 * START_BINS * self.width
    }

    fn pre_split(&self) -> Block {
        Block { name: "pre_split_block".into(), input: 8 * self.width, output: 16 * self.width, stride: [1, 1], fold: [1, 1], bins: START_BINS }
    }

    /// The stream both stereo sides run through.
    fn stream(&self) -> Vec<Block> {
        let mut bins = START_BINS;
        let mut input = 8 * self.width;
        [(8, [2, 2]), (4, [2, 2]), (4, [1, 2]), (4, [1, 2]), (2, [1, 4]), (2, [1, 2]), (1, [1, 2])]
            .into_iter()
            .enumerate()
            .map(|(i, (mult, stride))| {
                // From the second block on the frame count is even.
                let fold = if mult <= 4 { [2, 4 / mult] } else { [1, 1] };
                let block = Block { name: format!("decoder_stream.{i}"), input, output: mult * self.width, stride, fold, bins };
                bins *= stride[1];
                input = block.output;
                block
            })
            .collect()
    }

    /// 7x7. Folding 2 frames by 16 bins gives 64 GEMM rows for the two output
    /// channels and a ninth of the columns an unfolded `Im2col` would hold.
    fn output_conv(&self) -> Conv2 {
        Conv2 { input: self.width, output: 2, axes: [Axis::Conv { kernel: 7, fold: 2 }, Axis::Conv { kernel: 7, fold: 16 }] }
    }

    pub(crate) fn weights(&self) -> Vec<WeightSpec> {
        let mut specs = Vec::new();
        let mut layer = |name: String, output: usize, shape: Vec<usize>, kind: WeightKind| {
            specs.push(WeightSpec { name: format!("{name}.bias"), shape: vec![output], kind: WeightKind::Vector });
            specs.push(WeightSpec { name: format!("{name}.weight"), shape, kind });
        };
        let pointwise = |input: usize, output: usize| (output, vec![output, input], WeightKind::Pointwise);
        let conv = |c: Conv2| (c.output, vec![c.output, c.axes[0].kernel(), c.axes[1].kernel(), c.input], WeightKind::Conv(c));
        let (latent, wide) = (self.latent_channels, self.bottleneck());
        for (name, input) in [("conv1", latent), ("conv2", wide), ("shortcut", latent)] {
            let (output, shape, kind) = pointwise(input, wide);
            layer(format!("bottleneck_block.{name}"), output, shape, kind);
        }
        let mut snakes = vec![("bottleneck_block.act".to_string(), latent), ("bottleneck_block.act2".to_string(), wide)];
        for block in std::iter::once(self.pre_split()).chain(self.stream()) {
            for (name, (output, shape, kind)) in [
                ("conv1", conv(block.conv())),
                ("transposed_conv", conv(block.up())),
                ("projection", pointwise(block.input, block.output)),
            ] {
                layer(format!("{}.{name}", block.name), output, shape, kind);
            }
            snakes.push((format!("{}.act", block.name), block.bins));
        }
        let (output, shape, kind) = conv(self.output_conv());
        layer("output_conv".into(), output, shape, kind);
        for (name, len) in snakes {
            for part in ["alpha", "inverse_beta"] {
                specs.push(WeightSpec { name: format!("{name}.{part}"), shape: vec![len], kind: WeightKind::Vector });
            }
        }
        specs
    }
}

/// `decoder/weights.safetensors`: weight norm and the snake exponentials are
/// already folded, convolutions are stored `[out, kernel_t, kernel_f, in]`.
pub struct SpecDecoderWeights {
    header: MlxSafetensorsHeader,
    shape: SpecDecoderShape,
}

impl SpecDecoderWeights {
    /// Read the header and check every tensor's name, type and shape.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let header = MlxSafetensorsHeader::load(path)?;
        let dims = |name: &str, rank: usize| -> Result<&[u64]> {
            header.tensor(name).map(|t| t.shape.as_slice()).filter(|s| s.len() == rank)
                .ok_or_else(|| DiffusionError::model(format!("flash decoder: no rank-{rank} tensor {name}")))
        };
        let shape = SpecDecoderShape {
            width: dims("output_conv.weight", 4)?[3] as usize,
            latent_channels: dims("bottleneck_block.conv1.weight", 2)?[1] as usize,
        };
        if shape.width == 0 || shape.latent_channels == 0 {
            return Err(DiffusionError::model("flash decoder: empty weights"));
        }
        let specs = shape.weights();
        for spec in &specs {
            let entry = header.tensor(&spec.name)
                .ok_or_else(|| DiffusionError::model(format!("flash decoder: missing tensor {}", spec.name)))?;
            if entry.dtype != MlxDType::F32 || !entry.shape.iter().map(|&n| n as usize).eq(spec.shape.iter().copied()) {
                return Err(DiffusionError::model(format!(
                    "flash decoder: {} is {:?} {:?}, expected F32 {:?}", spec.name, entry.dtype, entry.shape, spec.shape)));
            }
        }
        if header.tensors.len() != specs.len() {
            let known: std::collections::HashSet<_> = specs.iter().map(|s| s.name.as_str()).collect();
            let mut extra: Vec<_> = header.tensors.keys().filter(|n| !known.contains(n.as_str())).collect();
            extra.sort();
            return Err(DiffusionError::model(format!("flash decoder: unknown tensors {extra:?}")));
        }
        Ok(Self { header, shape })
    }

    pub fn shape(&self) -> SpecDecoderShape {
        self.shape
    }

    fn read(&self, name: &str) -> Result<Vec<f32>> {
        let values = read_output(&self.header.read_tensor_bytes(name)?);
        if !values.iter().all(|x| x.is_finite()) {
            return Err(DiffusionError::model(format!("flash decoder: {name} is not finite")));
        }
        Ok(values)
    }
}

/// A network that turns latents into the left and right spectra.
pub trait SpecNetwork {
    fn latent_channels(&self) -> usize;

    /// `latents` is `[frames][channels]`. Each side is
    /// `[re|im][4 * frames][2048]`. `cancelled` is polled between passes.
    fn spectra(&mut self, latents: &[f32], cancelled: &mut dyn FnMut() -> bool) -> Result<[Vec<f32>; 2]>;
}

fn check_cancel(cancelled: &mut dyn FnMut() -> bool) -> Result<()> {
    if cancelled() { Err(DiffusionError::Cancelled) } else { Ok(()) }
}

fn latent_frames(latents: &[f32], channels: usize) -> Result<usize> {
    if channels == 0 {
        return Err(DiffusionError::workflow("flash decoder: the network has no latent channels"));
    }
    if latents.len() % channels != 0 {
        return Err(DiffusionError::workflow(format!("flash decoder: {} latent values are not whole {channels}-channel frames", latents.len())));
    }
    Ok(latents.len() / channels)
}

// ---------------------------------------------------------------------------
// CPU reference
// ---------------------------------------------------------------------------

/// `[channels][time][freq]`.
#[derive(Clone, Debug, PartialEq)]
struct Field {
    channels: usize,
    time: usize,
    bins: usize,
    data: Vec<f32>,
}

impl Field {
    fn zeros(channels: usize, time: usize, bins: usize) -> Self {
        Self { channels, time, bins, data: vec![0.0; channels * time * bins] }
    }

    fn row(&self, channel: usize, time: usize) -> &[f32] {
        let start = (channel * self.time + time) * self.bins;
        &self.data[start..start + self.bins]
    }

    fn row_mut(&mut self, channel: usize, time: usize) -> &mut [f32] {
        let start = (channel * self.time + time) * self.bins;
        &mut self.data[start..start + self.bins]
    }

    fn add_bias(&mut self, bias: &[f32]) {
        let plane = self.time * self.bins;
        for (plane, &b) in self.data.chunks_exact_mut(plane).zip(bias) {
            plane.iter_mut().for_each(|x| *x += b);
        }
    }
}

/// `x + inverse_beta * sin(alpha * x)^2`.
fn snake(x: f32, alpha: f32, inverse_beta: f32) -> f32 {
    let s = (x * alpha).sin();
    x + inverse_beta * s * s
}

/// Snake with one parameter pair per position of the innermost axis: channels
/// of a `[time][channel]` buffer (1D) or bins of a [`Field`] (2D).
fn snake_rows(data: &mut [f32], alpha: &[f32], inverse_beta: &[f32]) {
    for row in data.chunks_exact_mut(alpha.len()) {
        for ((x, &a), &b) in row.iter_mut().zip(alpha).zip(inverse_beta) {
            *x = snake(*x, a, b);
        }
    }
}

/// Convolution by definition: same-padded, stride 1.
fn conv_direct(x: &Field, w: &[f32], output: usize, [kt, kf]: [usize; 2]) -> Field {
    let mut y = Field::zeros(output, x.time, x.bins);
    let (pt, pf) = (kt / 2, kf / 2);
    for o in 0..output {
        for t in 0..x.time {
            for k in 0..kt {
                let Some(source) = (t + k).checked_sub(pt).filter(|&s| s < x.time) else { continue };
                for l in 0..kf {
                    let weights = &w[((o * kt + k) * kf + l) * x.channels..][..x.channels];
                    // Output bin f reads input bin f + l - pf.
                    let (dst, src) = (pf.saturating_sub(l), l.saturating_sub(pf));
                    let n = x.bins.saturating_sub(dst.max(src));
                    for (i, &w) in weights.iter().enumerate() {
                        let input = &x.row(i, source)[src..src + n];
                        for (y, &x) in y.row_mut(o, t)[dst..dst + n].iter_mut().zip(input) {
                            *y += w * x;
                        }
                    }
                }
            }
        }
    }
    y
}

/// Transposed convolution by definition: every input scatters its kernel.
fn conv_transpose_direct(x: &Field, w: &[f32], output: usize, [st, sf]: [usize; 2], [kt, kf]: [usize; 2]) -> Field {
    let (pt, pf) = ((kt - st) / 2, (kf - sf) / 2);
    let size = |n: usize, s: usize, k: usize, p: usize| (n - 1) * s + k - 2 * p;
    let mut y = Field::zeros(output, size(x.time, st, kt, pt), size(x.bins, sf, kf, pf));
    let out_time = y.time;
    for o in 0..output {
        for t in 0..x.time {
            for k in 0..kt {
                let Some(target) = (t * st + k).checked_sub(pt).filter(|&n| n < out_time) else { continue };
                for l in 0..kf {
                    let weights = &w[((o * kt + k) * kf + l) * x.channels..][..x.channels];
                    for (i, &w) in weights.iter().enumerate() {
                        let out = y.row_mut(o, target);
                        for (f, &x) in x.row(i, t).iter().enumerate() {
                            if let Some(y) = (f * sf + l).checked_sub(pf).and_then(|n| out.get_mut(n)) {
                                *y += w * x;
                            }
                        }
                    }
                }
            }
        }
    }
    y
}

/// The decoder by its definition, in f32 on one thread: a test oracle.
pub struct CpuSpecNetwork {
    shape: SpecDecoderShape,
    weights: HashMap<String, Vec<f32>>,
}

impl CpuSpecNetwork {
    pub fn new(weights: &SpecDecoderWeights) -> Result<Self> {
        let shape = weights.shape();
        let weights = shape.weights().into_iter()
            .map(|spec| Ok((weights.read(&spec.name)?, spec.name)))
            .map(|r: Result<_>| r.map(|(data, name)| (name, data)))
            .collect::<Result<_>>()?;
        Ok(Self { shape, weights })
    }

    fn get(&self, layer: &str, part: &str) -> &[f32] {
        &self.weights[&format!("{layer}.{part}")]
    }

    /// `[time][in]` to `[time][out]`.
    fn linear(&self, x: &[f32], layer: &str) -> Vec<f32> {
        let (w, bias) = (self.get(layer, "weight"), self.get(layer, "bias"));
        let input = w.len() / bias.len();
        x.chunks_exact(input)
            .flat_map(|x| w.chunks_exact(input).zip(bias).map(move |(w, &b)| b + w.iter().zip(x).map(|(w, x)| w * x).sum::<f32>()))
            .collect()
    }

    fn act(&self, data: &mut [f32], layer: &str) {
        snake_rows(data, self.get(layer, "alpha"), self.get(layer, "inverse_beta"));
    }

    fn block(&self, x: &Field, block: &Block) -> Field {
        let name = |part: &str| format!("{}.{part}", block.name);
        let mut h = x.clone();
        self.act(&mut h.data, &name("act"));
        let mut h = conv_direct(&h, self.get(&name("conv1"), "weight"), block.output, [3, 3]);
        h.add_bias(self.get(&name("conv1"), "bias"));
        self.act(&mut h.data, &name("act"));
        let kernel = block.up().axes.map(Axis::kernel);
        let mut h = conv_transpose_direct(&h, self.get(&name("transposed_conv"), "weight"), block.output, block.stride, kernel);
        h.add_bias(self.get(&name("transposed_conv"), "bias"));
        let mut shortcut = conv_direct(x, self.get(&name("projection"), "weight"), block.output, [1, 1]);
        shortcut.add_bias(self.get(&name("projection"), "bias"));
        for c in 0..h.channels {
            for t in 0..h.time {
                let source = shortcut.row(c, t / block.stride[0]);
                for (f, y) in h.row_mut(c, t).iter_mut().enumerate() {
                    *y += source[f / block.stride[1]];
                }
            }
        }
        h
    }
}

impl SpecNetwork for CpuSpecNetwork {
    fn latent_channels(&self) -> usize {
        self.shape.latent_channels
    }

    fn spectra(&mut self, latents: &[f32], cancelled: &mut dyn FnMut() -> bool) -> Result<[Vec<f32>; 2]> {
        let frames = latent_frames(latents, self.shape.latent_channels)?;
        if frames == 0 {
            return Ok([Vec::new(), Vec::new()]);
        }
        check_cancel(cancelled)?;
        let mut h = latents.to_vec();
        self.act(&mut h, "bottleneck_block.act");
        let mut h = self.linear(&h, "bottleneck_block.conv1");
        self.act(&mut h, "bottleneck_block.act2");
        let mut h = self.linear(&h, "bottleneck_block.conv2");
        for (h, s) in h.iter_mut().zip(self.linear(latents, "bottleneck_block.shortcut")) {
            *h += s;
        }
        // Bottleneck channel `8 * c + f` is channel c, bin f.
        let wide = self.shape.bottleneck();
        let mut z = Field::zeros(wide / START_BINS, frames, START_BINS);
        for c in 0..z.channels {
            for t in 0..frames {
                z.row_mut(c, t).copy_from_slice(&h[t * wide + c * START_BINS..][..START_BINS]);
            }
        }
        let z = self.block(&z, &self.shape.pre_split());
        let half = z.data.len() / 2;
        let mut side = |data: &[f32]| -> Result<Vec<f32>> {
            check_cancel(cancelled)?;
            let mut x = Field { channels: z.channels / 2, time: z.time, bins: z.bins, data: data.to_vec() };
            for block in self.shape.stream() {
                x = self.block(&x, &block);
            }
            let mut y = conv_direct(&x, self.get("output_conv", "weight"), 2, [7, 7]);
            y.add_bias(self.get("output_conv", "bias"));
            Ok(y.data)
        };
        Ok([side(&z.data[..half])?, side(&z.data[half..])?])
    }
}

// ---------------------------------------------------------------------------
// ggml graph
// ---------------------------------------------------------------------------

/// Storage of the GEMM weights. Biases, snake parameters and activations are
/// always f32.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlashDecoderPrecision {
    /// What ships.
    F16,
    /// Full f32 products, to measure the f16 path against. Slow on Metal, whose
    /// matrix kernel only multiplies halves.
    F32,
}

/// Metal's matrix kernel takes over from the vector kernel at this row length.
const METAL_MATRIX_ROW: usize = 64;

impl FlashDecoderPrecision {
    fn ty(self) -> TensorType {
        match self {
            FlashDecoderPrecision::F16 => TensorType::F16,
            FlashDecoderPrecision::F32 => TensorType::F32,
        }
    }

    fn encode(self, name: &str, values: &[f32]) -> Result<Vec<u8>> {
        if self == FlashDecoderPrecision::F32 {
            return Ok(bytes_f32(values).to_vec());
        }
        let mut bytes = Vec::with_capacity(values.len() * 2);
        for &value in values {
            let half = f32_to_f16_rn(value);
            if half & 0x7c00 == 0x7c00 {
                return Err(DiffusionError::model(format!("flash decoder: {name} does not fit f16")));
            }
            bytes.extend_from_slice(&half.to_le_bytes());
        }
        Ok(bytes)
    }
}

struct Builder<'a> {
    ctx: &'a mut Context,
    ids: &'a HashMap<String, TensorId>,
    device: GraphDevice,
    im2col_bytes: usize,
    /// Tensors to compute first, in this order.
    early: Vec<TensorId>,
}

impl Builder<'_> {
    fn weight(&self, layer: &str, part: &str) -> IrResult<TensorId> {
        self.ids.get(&format!("{layer}.{part}")).copied().ok_or_else(|| format!("missing weight {layer}.{part}"))
    }

    fn dims(&self, x: TensorId) -> IrResult<[usize; 4]> {
        Ok(self.ctx.tensor(x).ok_or("missing activation")?.ne.map(|n| n as usize))
    }

    fn unary(&mut self, op: Op, x: TensorId) -> IrResult<TensorId> {
        let ne = self.ctx.tensor(x).ok_or("missing activation")?.ne;
        let desc = TensorDesc::new(TensorType::F32, TensorLayout::for_ggml(TensorType::F32, &ne)?, A);
        self.ctx.new_op_tensor(desc, op, &[x])
    }

    /// Parameters broadcast from ggml axis 0: channels (1D) or bins (2D).
    fn snake(&mut self, x: TensorId, layer: &str) -> IrResult<TensorId> {
        let (alpha, inverse_beta) = (self.weight(layer, "alpha")?, self.weight(layer, "inverse_beta")?);
        let y = self.ctx.binary_like_a(Op::Mul, x, alpha, A)?;
        let y = self.unary(Op::Sin, y)?;
        let y = self.unary(Op::Sqr, y)?;
        let y = self.ctx.binary_like_a(Op::Mul, y, inverse_beta, A)?;
        self.ctx.binary_like_a(Op::Add, x, y, A)
    }

    /// `w * x`. Metal's matrix kernel rounds both operands to half, whatever
    /// their type, so f32 weights go through the vector kernel there: as a sum
    /// over pieces of the row that are too short for the matrix kernel.
    fn product(&mut self, w: TensorId, x: TensorId) -> IrResult<TensorId> {
        let ([len, rows, ..], [_, n, ..]) = (self.dims(w)?, self.dims(x)?);
        let exact = self.ctx.tensor(w).is_some_and(|w| w.desc.ty == TensorType::F32);
        if self.device != GraphDevice::Metal || !exact || len < METAL_MATRIX_ROW {
            return self.ctx.mul_mat(w, x, A);
        }
        let step = METAL_MATRIX_ROW / 2;
        let mut sum = None;
        for start in (0..len).step_by(step) {
            let part = step.min(len - start) as i64;
            let w = self.ctx.view_2d(w, part, rows as i64, len * 4, start * 4)?;
            let x = self.ctx.view_2d(x, part, n as i64, len * 4, start * 4)?;
            let y = self.ctx.mul_mat(w, x, A)?;
            sum = Some(match sum {
                Some(sum) => self.ctx.binary_like_a(Op::Add, sum, y, A)?,
                None => y,
            });
        }
        sum.ok_or_else(|| "empty product".into())
    }

    /// `[in, n]` to `[out, phases * n]`, bias included.
    fn linear(&mut self, x: TensorId, layer: &str) -> IrResult<TensorId> {
        let (w, bias) = (self.weight(layer, "weight")?, self.weight(layer, "bias")?);
        let y = self.product(w, x)?;
        let (channels, [rows, n, ..]) = (self.dims(bias)?[0], self.dims(y)?);
        let y = self.ctx.reshape(y, &[channels as i64, (rows / channels * n) as i64])?;
        self.ctx.binary_like_a(Op::Add, y, bias, A)
    }

    /// `[channels, freq, time]` to `[freq, time, channels]`.
    fn channels_last(&mut self, x: TensorId) -> IrResult<TensorId> {
        let y = self.ctx.permute(x, [2, 0, 1, 3])?;
        self.ctx.cont(y)
    }

    fn pointwise(&mut self, x: TensorId, layer: &str) -> IrResult<TensorId> {
        let [bins, time, channels, _] = self.dims(x)?;
        let y = self.ctx.permute(x, [1, 2, 0, 3])?;
        let y = self.ctx.cont(y)?;
        let y = self.ctx.reshape(y, &[channels as i64, (bins * time) as i64])?;
        let y = self.linear(y, layer)?;
        let channels = self.dims(y)?[0];
        let y = self.ctx.reshape(y, &[channels as i64, bins as i64, time as i64])?;
        self.channels_last(y)
    }

    fn conv(&mut self, x: TensorId, layer: &str, conv: Conv2) -> IrResult<TensorId> {
        let [bins, time, ..] = self.dims(x)?;
        let [t, f] = conv.axes;
        let cols_f = f.columns(bins);
        let column = conv.column_len();
        // Metal's matrix kernel stages both operands as half, so half columns
        // cost no accuracy there. CUDA and the narrow fallbacks take f32.
        let half = self.device == GraphDevice::Metal && column >= METAL_MATRIX_ROW && cols_f * t.columns(time) >= 64
            && self.ctx.tensor(self.weight(layer, "weight")?).is_some_and(|w| w.desc.ty == TensorType::F16);
        let ty = if half { TensorType::F16 } else { TensorType::F32 };
        let row_bytes = column * cols_f * if half { 2 } else { 4 };
        let mut parts = t.strips(time, self.im2col_bytes / row_bytes).into_iter()
            .map(|strip| self.conv_strip(x, layer, conv, ty, strip))
            .collect::<IrResult<Vec<_>>>()?;
        // Pairwise, so each value is copied log2(strips) times.
        while parts.len() > 1 {
            parts = parts.chunks(2).map(|pair| match *pair {
                [a, b] => self.ctx.concat(a, b, 2, A),
                _ => Ok(pair[0]),
            }).collect::<IrResult<_>>()?;
        }
        let mut y = parts[0];
        if t.crop() + f.crop() > 0 {
            let row = conv.output * 4;
            let plane = row * cols_f * f.phases();
            y = self.ctx.view_3d(y, conv.output as i64, f.output(bins) as i64, t.output(time) as i64,
                row, plane, f.crop() * row + t.crop() * plane)?;
        }
        self.channels_last(y)
    }

    /// The strip's columns as `[channels, freq, time]`, uncropped.
    fn conv_strip(&mut self, x: TensorId, layer: &str, conv: Conv2, ty: TensorType, strip: Strip) -> IrResult<TensorId> {
        let [bins, time, channels, _] = self.dims(x)?;
        let [t, f] = conv.axes;
        let Strip { cols, rows, pad, skip, .. } = strip;
        let input = if rows == (0..time) { x } else {
            let view = self.ctx.view_3d(x, bins as i64, rows.len() as i64, channels as i64, bins * 4, bins * time * 4, rows.start * bins * 4)?;
            self.ctx.cont(view)?
        };
        let w = self.weight(layer, "weight")?;
        let kernel = self.ctx.reshape(w, &[f.taps() as i64, t.taps() as i64, conv.input as i64, (conv.output * conv.phases()) as i64])?;
        let x = self.ctx.im2col(kernel, input, f.stride() as i32, t.stride() as i32, f.pad() as i32, pad as i32, 1, 1, true, ty, A)?;
        let [column, cols_f, ..] = self.dims(x)?;
        let bytes = column * if ty == TensorType::F16 { 2 } else { 4 };
        let x = self.ctx.view_2d(x, column as i64, (cols_f * cols.len()) as i64, bytes, skip * cols_f * bytes)?;
        let y = self.linear(x, layer)?;
        let (c, pt, pf) = (conv.output as i64, t.phases() as i64, f.phases() as i64);
        let (cols_f, cols_t) = (cols_f as i64, cols.len() as i64);
        let y = if pt == 1 { y } else {
            // [c, phase_f, phase_t, col_f, col_t]: bring col_f to phase_f.
            let y = self.ctx.reshape(y, &[c * pf, pt, cols_f, cols_t])?;
            let y = self.ctx.permute(y, [0, 2, 1, 3])?;
            self.ctx.cont(y)?
        };
        self.ctx.reshape(y, &[c, pf * cols_f, pt * cols_t])
    }

    fn block(&mut self, x: TensorId, block: &Block) -> IrResult<TensorId> {
        let name = |part: &str| format!("{}.{part}", block.name);
        // Projected first, so that the block's input is free during the
        // transposed convolution; upsampled last, for the same reason.
        let mut shortcut = self.pointwise(x, &name("projection"))?;
        self.early.push(shortcut);
        let h = self.snake(x, &name("act"))?;
        let h = self.conv(h, &name("conv1"), block.conv())?;
        let h = self.snake(h, &name("act"))?;
        let h = self.conv(h, &name("transposed_conv"), block.up())?;
        if block.stride != [1, 1] {
            let [bins, time, channels, _] = self.dims(h)?;
            shortcut = self.ctx.upscale_ext(shortcut, bins as i64, time as i64, channels as i64, 1, ScaleMode::Nearest, false, false, A)?;
        }
        self.ctx.binary_like_a(Op::Add, h, shortcut, A)
    }

    /// `[latent_channels, frames]` to `[8, frames, 16 * width]`.
    fn trunk(&mut self, x: TensorId, shape: SpecDecoderShape) -> IrResult<TensorId> {
        let frames = self.dims(x)?[1] as i64;
        let h = self.snake(x, "bottleneck_block.act")?;
        let h = self.linear(h, "bottleneck_block.conv1")?;
        let h = self.snake(h, "bottleneck_block.act2")?;
        let h = self.linear(h, "bottleneck_block.conv2")?;
        let shortcut = self.linear(x, "bottleneck_block.shortcut")?;
        let h = self.ctx.binary_like_a(Op::Add, h, shortcut, A)?;
        let h = self.ctx.reshape(h, &[START_BINS as i64, (shape.bottleneck() / START_BINS) as i64, frames])?;
        let h = self.ctx.permute(h, [0, 2, 1, 3])?;
        let h = self.ctx.cont(h)?;
        self.block(h, &shape.pre_split())
    }

    /// The first blocks of one stereo side, at all of the chunk's frames.
    fn head(&mut self, mut x: TensorId, shape: SpecDecoderShape) -> IrResult<TensorId> {
        for block in &shape.stream()[..HEAD_BLOCKS] {
            x = self.block(x, block)?;
        }
        Ok(x)
    }

    /// The remaining blocks, to `[2048, window, 2]`.
    fn tail(&mut self, mut x: TensorId, shape: SpecDecoderShape) -> IrResult<TensorId> {
        for block in &shape.stream()[HEAD_BLOCKS..] {
            x = self.block(x, block)?;
        }
        self.conv(x, "output_conv", shape.output_conv())
    }
}

/// Allocate the packed weights at the start of a new context that also has
/// room for `state_bytes` of inputs.
fn weight_context(specs: &[WeightSpec], precision: FlashDecoderPrecision, device: GraphDevice, state_bytes: usize) -> IrResult<(Context, HashMap<String, TensorId>)> {
    let tensors: Vec<(TensorType, Vec<i64>)> = specs.iter().map(|spec| match spec.kind {
        WeightKind::Vector => (TensorType::F32, vec![spec.shape[0] as i64]),
        WeightKind::Pointwise => (precision.ty(), vec![spec.shape[1] as i64, spec.shape[0] as i64]),
        WeightKind::Conv(conv) => (precision.ty(), vec![conv.column_len() as i64, (conv.output * conv.phases()) as i64]),
    }).collect();
    let bytes: usize = tensors.iter().map(|(ty, ne)| padded(ne.iter().product::<i64>() as usize * if *ty == TensorType::F16 { 2 } else { 4 })).sum();
    let mut ctx = arena_context(bytes + state_bytes, device);
    let mut ids = HashMap::new();
    for (spec, (ty, ne)) in specs.iter().zip(&tensors) {
        ids.insert(spec.name.clone(), ctx.new_named_tensor(&spec.name, *ty, ne.len(), ne, BufferUsage::Weights)?);
    }
    ctx.set_no_alloc(true);
    Ok((ctx, ids))
}

fn ordered_graph(ctx: &Context, early: &[TensorId], output: TensorId) -> IrResult<Graph> {
    let mut graph = Graph::new();
    for &id in early {
        graph.build_forward_expand(ctx, id)?;
    }
    graph.build_forward_expand(ctx, output)?;
    graph.add_leaf(output);
    Ok(graph)
}

/// The passes over one context, planned but not compiled.
struct Graphs {
    ctx: Context,
    ids: HashMap<String, TensorId>,
    /// Trunk, head and tail: graph, input, output.
    passes: [(Graph, TensorId, TensorId); 3],
}

impl Graphs {
    fn new(shape: SpecDecoderShape, frames: usize, precision: FlashDecoderPrecision, device: GraphDevice, limits: Limits) -> IrResult<Self> {
        type Build = fn(&mut Builder<'_>, TensorId, SpecDecoderShape) -> IrResult<TensorId>;
        let tail = &shape.stream()[HEAD_BLOCKS];
        let window = limits.tail_window.min(frames * STFT_PER_LATENT);
        let passes: [(Build, Vec<i64>); 3] = [
            (|b, x, shape| b.trunk(x, shape), vec![shape.latent_channels as i64, frames as i64]),
            (|b, x, shape| b.head(x, shape), vec![START_BINS as i64, frames as i64, 8 * shape.width as i64]),
            (|b, x, shape| b.tail(x, shape), vec![tail.bins as i64, window as i64, tail.input as i64]),
        ];
        let state = passes.iter().map(|(_, ne)| padded(ne.iter().product::<i64>() as usize * 4)).sum();
        let (mut ctx, ids) = weight_context(&shape.weights(), precision, device, state)?;
        // Every leaf lies before the first planned activation.
        let inputs = passes.iter().map(|(_, ne)| leaf(&mut ctx, TensorType::F32, ne)).collect::<IrResult<Vec<_>>>()?;
        let mut build = |i: usize| -> IrResult<_> {
            let mut b = Builder { ctx: &mut ctx, ids: &ids, device, im2col_bytes: limits.im2col_bytes, early: Vec::new() };
            let output = passes[i].0(&mut b, inputs[i], shape)?;
            let early = b.early;
            Ok((ordered_graph(&ctx, &early, output)?, inputs[i], output))
        };
        let passes = [build(0)?, build(1)?, build(2)?];
        Ok(Self { ctx, ids, passes })
    }
}

/// Pack one tensor at a time and hand its device bytes to `put`.
fn pack_weights(
    specs: &[WeightSpec],
    precision: FlashDecoderPrecision,
    read: &dyn Fn(&str) -> Result<Vec<f32>>,
    put: &mut dyn FnMut(&str, &[u8]) -> Result<()>,
) -> Result<()> {
    for spec in specs {
        let values = read(&spec.name)?;
        match spec.kind {
            WeightKind::Vector => put(&spec.name, bytes_f32(&values))?,
            WeightKind::Pointwise => put(&spec.name, &precision.encode(&spec.name, &values)?)?,
            WeightKind::Conv(conv) => put(&spec.name, &precision.encode(&spec.name, &conv.pack(&values))?)?,
        }
    }
    Ok(())
}

/// Plan with immediate reuse of dead activations. The default plan rests
/// them for many operations, which at these activation sizes costs three
/// times the memory.
fn plan_metal(ctx: &Context, graph: &Graph, runtime: &metal::MetalRuntime) -> Result<metal::MetalPreparedGraph> {
    metal::prepare_graph_with_reuse_cooldown(ctx, graph, runtime.features(), 0).map_err(DiffusionError::model)
}

/// Compile graphs that share the weights and one scratch arena, so they must
/// run one at a time.
fn compile(runtime: &DeviceRuntime, ctx: &Context, graphs: &[(&Graph, &[TensorId])]) -> Result<Vec<DeviceGraphSession>> {
    let DeviceRuntime::Metal(runtime) = runtime else {
        return runtime.compile_graphs(ctx, graphs);
    };
    let plans = graphs.iter().map(|(graph, _)| plan_metal(ctx, graph, runtime)).collect::<Result<Vec<_>>>()?;
    let weights: usize = ctx.tensors().iter()
        .filter(|t| t.op == Op::None && t.desc.usage == BufferUsage::Weights)
        .map(|t| padded(t.nbytes()))
        .sum();
    let arena = plans.iter().map(|p| p.main_buffer_size).max().unwrap_or(0).saturating_sub(weights);
    let buffer = |bytes: usize| runtime.create_buffer(bytes.max(1), BufferStorageMode::Shared).map_err(DiffusionError::model);
    let buffers = metal::MetalContextBuffers { ro_buffer: Some(buffer(weights)?), ro_split: weights, main_buffer: buffer(arena)? };
    plans.iter().map(|plan| {
        metal::MetalGraphSession::from_runtime_with_context_buffers(runtime.clone(), plan, &buffers, BufferStorageMode::Shared)
            .map(DeviceGraphSession::Metal).map_err(DiffusionError::model)
    }).collect()
}

struct Pass {
    session: DeviceGraphSession,
    input: TensorId,
    output: TensorId,
}

impl Pass {
    fn run(&self, ctx: &Context, input: &[f32]) -> Result<Vec<f32>> {
        let run = self.session.execute(ctx, &[(self.input, bytes_f32(input))], &[self.output])?;
        Ok(read_output(&run.outputs[&self.output]))
    }
}

/// The decoder compiled for one chunk length: a trunk, then for each stereo
/// side in turn a head and a windowed tail. Reusing the small graphs bounds
/// activation memory and keeps each GPU submission short.
pub struct GraphSpecNetwork {
    ctx: Context,
    passes: [Pass; 3],
    shape: SpecDecoderShape,
    frames: usize,
    windows: ChunkPlan,
}

impl GraphSpecNetwork {
    pub fn new(runtime: &DeviceRuntime, weights: &SpecDecoderWeights, frames: usize, precision: FlashDecoderPrecision) -> Result<Self> {
        Self::with_limits(runtime, weights, frames, precision, LIMITS)
    }

    fn with_limits(runtime: &DeviceRuntime, weights: &SpecDecoderWeights, frames: usize, precision: FlashDecoderPrecision, limits: Limits) -> Result<Self> {
        if frames == 0 {
            return Err(DiffusionError::workflow("flash decoder: no latent frames"));
        }
        let shape = weights.shape();
        let specs = shape.weights();
        let device = runtime.device();
        let Graphs { mut ctx, ids, passes } = Graphs::new(shape, frames, precision, device, limits).map_err(DiffusionError::model)?;
        let read = |name: &str| weights.read(name);
        // CUDA uploads the context image when it compiles; Metal has no host
        // image and takes the weights straight into its buffers afterwards.
        if device == GraphDevice::Cuda {
            pack_weights(&specs, precision, &read, &mut |name, bytes| ctx.write_tensor_data(ids[name], bytes).map_err(DiffusionError::model))?;
        }
        let outputs = passes.each_ref().map(|pass| [pass.2]);
        let family: Vec<_> = passes.iter().zip(&outputs).map(|(pass, output)| (&pass.0, &output[..])).collect();
        let sessions = compile(runtime, &ctx, &family)?;
        if device == GraphDevice::Metal {
            pack_weights(&specs, precision, &read, &mut |name, bytes| write_metal_tensor(&sessions[0], &ctx, ids[name], bytes))?;
        }
        let passes: Vec<Pass> = sessions.into_iter().zip(&passes)
            .map(|(session, &(_, input, output))| Pass { session, input, output })
            .collect();
        let passes = passes.try_into().map_err(|_| DiffusionError::model("flash decoder: a graph has no session"))?;
        let windows = ChunkPlan { chunk: limits.tail_window, overlap: 2 * TAIL_REACH };
        Ok(Self { ctx, passes, shape, frames, windows })
    }

    /// One stereo side of the trunk's output to its spectrum.
    fn side(&self, z: &[f32], cancelled: &mut dyn FnMut() -> bool) -> Result<Vec<f32>> {
        check_cancel(cancelled)?;
        let rows = self.frames * STFT_PER_LATENT;
        let x = self.passes[1].run(&self.ctx, z)?;
        let mut spectrum = vec![0.0; 2 * rows * FLASH_BINS];
        let bins = self.shape.stream()[HEAD_BLOCKS].bins;
        for window in self.windows.chunks(rows)? {
            check_cancel(cancelled)?;
            let mut input = Vec::with_capacity(x.len() / rows * window.input.len());
            for channel in x.chunks_exact(rows * bins) {
                input.extend_from_slice(&channel[window.input.start * bins..window.input.end * bins]);
            }
            let y = self.passes[2].run(&self.ctx, &input)?;
            let emit = window.emit.start * FLASH_BINS..window.emit.end * FLASH_BINS;
            let skip = (window.emit.start - window.input.start) * FLASH_BINS;
            for (part, y) in spectrum.chunks_exact_mut(rows * FLASH_BINS).zip(y.chunks_exact(window.input.len() * FLASH_BINS)) {
                part[emit.clone()].copy_from_slice(&y[skip..skip + emit.len()]);
            }
        }
        Ok(spectrum)
    }
}

impl SpecNetwork for GraphSpecNetwork {
    fn latent_channels(&self) -> usize {
        self.shape.latent_channels
    }

    fn spectra(&mut self, latents: &[f32], cancelled: &mut dyn FnMut() -> bool) -> Result<[Vec<f32>; 2]> {
        let frames = latent_frames(latents, self.shape.latent_channels)?;
        if frames != self.frames {
            return Err(DiffusionError::workflow(format!("flash decoder: {frames} frames for a graph of {}", self.frames)));
        }
        check_cancel(cancelled)?;
        let z = self.passes[0].run(&self.ctx, latents)?;
        let (left, right) = z.split_at(z.len() / 2);
        Ok([self.side(left, cancelled)?, self.side(right, cancelled)?])
    }
}

// ---------------------------------------------------------------------------
// iSTFT
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Complex {
    re: f64,
    im: f64,
}

/// Radix-2 inverse DFT, unscaled. f64 keeps the transform's own rounding far
/// below the f32 samples it produces.
struct InverseFft {
    /// `exp(2 pi i k / n)` for the first half turn.
    twiddles: Vec<Complex>,
    reversed: Vec<u32>,
}

impl InverseFft {
    fn new(n: usize) -> Self {
        assert!(n.is_power_of_two() && n >= 2);
        let twiddles = (0..n / 2).map(|k| {
            let (im, re) = (std::f64::consts::TAU * k as f64 / n as f64).sin_cos();
            Complex { re, im }
        }).collect();
        let shift = 32 - n.trailing_zeros();
        Self { twiddles, reversed: (0..n as u32).map(|i| i.reverse_bits() >> shift).collect() }
    }

    fn run(&self, x: &mut [Complex]) {
        let n = self.reversed.len();
        assert_eq!(x.len(), n);
        for (i, &j) in self.reversed.iter().enumerate() {
            if i < j as usize {
                x.swap(i, j as usize);
            }
        }
        let mut half = 1;
        while half < n {
            let step = n / (2 * half);
            for block in x.chunks_exact_mut(2 * half) {
                let (a, b) = block.split_at_mut(half);
                for ((a, b), w) in a.iter_mut().zip(b).zip(self.twiddles.iter().step_by(step)) {
                    let t = Complex { re: b.re * w.re - b.im * w.im, im: b.re * w.im + b.im * w.re };
                    *b = Complex { re: a.re - t.re, im: a.im - t.im };
                    *a = Complex { re: a.re + t.re, im: a.im + t.im };
                }
            }
            half *= 2;
        }
    }
}

/// `torch.istft(n_fft, hop, hann_window(n_fft), center=True)` for a stereo
/// pair: overlap-added windowed inverse transforms over the summed squared
/// window, without the first `n_fft / 2` samples.
pub struct StereoIstft {
    fft: InverseFft,
    window: Vec<f64>,
    hop: usize,
}

impl StereoIstft {
    pub fn new(n_fft: usize, hop: usize) -> Self {
        assert!(hop > 0 && hop <= n_fft / 2);
        // Periodic Hann.
        let window = (0..n_fft).map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / n_fft as f64).cos()).collect();
        Self { fft: InverseFft::new(n_fft), window, hop }
    }

    /// Each side is `[re|im][frames][bins]`, where `bins` is `n_fft / 2 + 1`,
    /// or `n_fft / 2` when the Nyquist bin is zero. Returns `samples`
    /// interleaved stereo samples.
    pub fn run(&self, sides: [&[f32]; 2], bins: usize, samples: usize) -> Result<Vec<f32>> {
        let n = self.window.len();
        let frames = sides[0].len() / (2 * bins.max(1));
        if !(n / 2..=n / 2 + 1).contains(&bins) || frames == 0 || sides.iter().any(|s| s.len() != 2 * frames * bins)
            || samples > n / 2 + (frames - 1) * self.hop
        {
            return Err(DiffusionError::workflow("flash iSTFT: spectrum shape"));
        }
        let mut sum = vec![Complex::default(); n + (frames - 1) * self.hop];
        let mut envelope = vec![0.0f64; sum.len()];
        let mut x = vec![Complex::default(); n];
        for frame in 0..frames {
            // Both sides are real signals, so left + i * right needs one
            // transform: extend each Hermitian spectrum and add.
            let bin = |side: usize, k: usize| {
                let at = frame * bins + k;
                (f64::from(sides[side][at]), f64::from(sides[side][frames * bins + at]))
            };
            x[0] = Complex { re: bin(0, 0).0, im: bin(1, 0).0 };
            x[n / 2] = if bins > n / 2 { Complex { re: bin(0, n / 2).0, im: bin(1, n / 2).0 } } else { Complex::default() };
            for k in 1..n / 2 {
                let ((lr, li), (rr, ri)) = (bin(0, k), bin(1, k));
                x[k] = Complex { re: lr - ri, im: li + rr };
                x[n - k] = Complex { re: lr + ri, im: rr - li };
            }
            self.fft.run(&mut x);
            let at = frame * self.hop;
            for (((sum, envelope), x), &w) in sum[at..].iter_mut().zip(&mut envelope[at..]).zip(&x).zip(&self.window) {
                sum.re += x.re * w;
                sum.im += x.im * w;
                *envelope += w * w;
            }
        }
        Ok(sum[n / 2..].iter().zip(&envelope[n / 2..]).take(samples).flat_map(|(x, &e)| {
            let scale = 1.0 / (e * n as f64);
            [(x.re * scale) as f32, (x.im * scale) as f32]
        }).collect())
    }
}

// ---------------------------------------------------------------------------
// Chunked decoding
// ---------------------------------------------------------------------------

/// Long songs decode in overlapping chunks. Every sample is taken from exactly
/// one chunk; a cut lies `overlap / 2` frames inside both neighbours.
#[derive(Clone, Copy, Debug)]
pub struct ChunkPlan {
    pub chunk: usize,
    pub overlap: usize,
}

/// Latent frames that one network run reads and that it emits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodeChunk {
    pub input: Range<usize>,
    pub emit: Range<usize>,
}

impl ChunkPlan {
    /// Every chunk of a song of at least `chunk` frames has that same length:
    /// the last one starts early instead of running short.
    /// No frames make no chunks; the overlap must be shorter than a chunk.
    pub fn chunks(&self, frames: usize) -> Result<Vec<DecodeChunk>> {
        if self.overlap >= self.chunk {
            return Err(DiffusionError::workflow(format!(
                "flash decoder: chunks of {} frames cannot overlap by {}", self.chunk, self.overlap)));
        }
        if frames == 0 {
            return Ok(Vec::new());
        }
        let last = frames.saturating_sub(self.chunk);
        let mut position = 0;
        Ok((0..last).step_by(self.chunk - self.overlap).chain([last]).map(|start| {
            let end = (start + self.chunk).min(frames);
            let stable = if start == last { end } else { end - self.overlap / 2 };
            let emit = position..stable;
            position = stable;
            DecodeChunk { input: start..end, emit }
        }).collect())
    }
}

/// One finished stretch of the song.
pub struct FlashPcm<'a> {
    /// Interleaved 48 kHz stereo, directly after the previous stretch. Not
    /// clamped: peaks can pass +-1.
    pub samples: &'a [f32],
    pub chunk: usize,
    pub chunks: usize,
}

/// Decode `[frames][channels]` latents, handing out PCM in song order.
/// `cancelled` is polled before each chunk, between network passes and before
/// each `emit`, and ends the run with [`DiffusionError::Cancelled`]. Empty
/// latents emit nothing.
pub fn decode_stream(
    network: &mut dyn SpecNetwork,
    plan: ChunkPlan,
    latents: &[f32],
    cancelled: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(FlashPcm<'_>) -> Result<()>,
) -> Result<()> {
    let channels = network.latent_channels();
    let chunks = plan.chunks(latent_frames(latents, channels)?)?;
    if chunks.is_empty() {
        return Ok(());
    }
    let istft = StereoIstft::new(FLASH_FFT_SIZE, FLASH_HOP);
    for (index, chunk) in chunks.iter().enumerate() {
        check_cancel(cancelled)?;
        let [left, right] = network.spectra(&latents[chunk.input.start * channels..chunk.input.end * channels], cancelled)?;
        if left.len() != 2 * chunk.input.len() * STFT_PER_LATENT * FLASH_BINS {
            return Err(DiffusionError::model("flash decoder: spectrum size"));
        }
        check_cancel(cancelled)?;
        let pcm = istft.run([&left, &right], FLASH_BINS, chunk.input.len() * FLASH_SAMPLES_PER_LATENT)?;
        if !pcm.iter().all(|x| x.is_finite()) {
            return Err(DiffusionError::model(format!("flash decoder: chunk {index} of {} is not finite", chunks.len())));
        }
        check_cancel(cancelled)?;
        let at = |frame: usize| (frame - chunk.input.start) * FLASH_SAMPLES_PER_LATENT * 2;
        emit(FlashPcm { samples: &pcm[at(chunk.emit.start)..at(chunk.emit.end)], chunk: index, chunks: chunks.len() })?;
    }
    Ok(())
}

/// The checked checkpoint. Holds no device state, so it stays `Send`; a decode
/// builds its graph and releases it at the end.
pub struct AceFlashDecoder {
    weights: SpecDecoderWeights,
}

impl AceFlashDecoder {
    /// `path` is `decoder/weights.safetensors`.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self { weights: SpecDecoderWeights::load(path)? })
    }

    pub fn decode_stream(
        &self,
        latents: &[f32],
        cancelled: &mut dyn FnMut() -> bool,
        emit: &mut dyn FnMut(FlashPcm<'_>) -> Result<()>,
    ) -> Result<()> {
        let frames = latent_frames(latents, self.weights.shape().latent_channels)?;
        if frames == 0 {
            return Ok(());
        }
        check_cancel(cancelled)?;
        let runtime = DeviceRuntime::new()?;
        let mut network = GraphSpecNetwork::new(&runtime, &self.weights, frames.min(FLASH_CHUNKS.chunk), FlashDecoderPrecision::F16)?;
        decode_stream(&mut network, FLASH_CHUNKS, latents, cancelled, emit)
    }

    /// The whole song as interleaved 48 kHz stereo, 1920 samples per frame.
    pub fn decode(&self, latents: &[f32], cancelled: &mut dyn FnMut() -> bool) -> Result<Vec<f32>> {
        let mut pcm = Vec::with_capacity(latents.len() / self.weights.shape().latent_channels * FLASH_SAMPLES_PER_LATENT * 2);
        self.decode_stream(latents, cancelled, &mut |part| {
            pcm.extend_from_slice(part.samples);
            Ok(())
        })?;
        Ok(pcm)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    struct Rng(u64);

    impl Rng {
        /// Uniform in `-1..1`.
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 40) as f32 / (1u64 << 23) as f32 - 1.0
        }

        fn vec(&mut self, n: usize, scale: f32) -> Vec<f32> {
            (0..n).map(|_| self.next() * scale).collect()
        }

        /// Small whole numbers: sums of products are exact in f32, so
        /// different summation orders must agree bit for bit.
        fn whole(&mut self, n: usize) -> Vec<f32> {
            (0..n).map(|_| (self.next() * 9.0).trunc()).collect()
        }
    }

    fn max_err(a: &[f32], b: &[f32]) -> f32 {
        assert_eq!(a.len(), b.len());
        assert!(a.iter().chain(b).all(|x| x.is_finite()));
        a.iter().zip(b).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max)
    }

    fn never() -> impl FnMut() -> bool {
        || false
    }

    /// `Im2col`, the GEMM and the crop, computed from their definitions.
    fn conv_by_columns(x: &Field, conv: Conv2, packed: &[f32]) -> Field {
        let [t, f] = conv.axes;
        let mut y = Field::zeros(conv.output, t.output(x.time), f.output(x.bins));
        let (out_time, out_bins) = (y.time, y.bins);
        for col_t in 0..t.columns(x.time) {
            for col_f in 0..f.columns(x.bins) {
                let mut column = Vec::with_capacity(conv.column_len());
                for i in 0..x.channels {
                    for tap_t in 0..t.taps() {
                        for tap_f in 0..f.taps() {
                            let at = (col_t * t.stride() + tap_t).checked_sub(t.pad()).filter(|&n| n < x.time)
                                .zip((col_f * f.stride() + tap_f).checked_sub(f.pad()).filter(|&n| n < x.bins));
                            column.push(at.map_or(0.0, |(time, bin)| x.row(i, time)[bin]));
                        }
                    }
                }
                for (row, weights) in packed.chunks_exact(column.len()).enumerate() {
                    let (channel, phase) = (row % conv.output, row / conv.output);
                    let time = (col_t * t.phases() + phase / f.phases()).checked_sub(t.crop()).filter(|&n| n < out_time);
                    let bin = (col_f * f.phases() + phase % f.phases()).checked_sub(f.crop()).filter(|&n| n < out_bins);
                    if let Some((time, bin)) = time.zip(bin) {
                        y.row_mut(channel, time)[bin] = weights.iter().zip(&column).map(|(w, x)| w * x).sum();
                    }
                }
            }
        }
        y
    }

    /// The decoder's strides `(1,1) (2,2) (1,2) (1,4)`, folded and not, others
    /// the packing also has to cover, then plain convolutions.
    fn convolutions(input: usize, output: usize) -> Vec<Conv2> {
        let one = |fold| Axis::Flipped { fold };
        let up = |stride| Axis::Up { stride };
        let conv = |kernel, folds: [usize; 2]| folds.map(|fold| Axis::Conv { kernel, fold });
        [[one(1), one(1)], [up(2), up(2)], [one(1), up(2)], [one(1), up(4)]].into_iter()
            .chain([[one(2), up(2)], [one(2), up(4)], [one(2), one(4)], [up(4), one(2)], [up(2), up(6)]])
            .chain([conv(3, [1, 1]), conv(3, [2, 1]), conv(3, [2, 2]), conv(3, [2, 4]), conv(7, [1, 1]), conv(7, [2, 16]), conv(5, [2, 4])])
            .map(|axes| Conv2 { input, output, axes })
            .collect()
    }

    fn direct(x: &Field, conv: Conv2, w: &[f32]) -> Field {
        let kernel = conv.axes.map(Axis::kernel);
        match conv.axes[0] {
            Axis::Conv { .. } => conv_direct(x, w, conv.output, kernel),
            _ => conv_transpose_direct(x, w, conv.output, conv.axes.map(upsampling), kernel),
        }
    }

    #[test]
    fn packed_convolutions_are_bit_exact() {
        let mut rng = Rng(11);
        for conv in convolutions(3, 5) {
            for (time, bins) in [(6, 16), (2, 32)] {
                let mut x = Field::zeros(conv.input, time, bins);
                x.data = rng.whole(x.data.len());
                let [kt, kf] = conv.axes.map(Axis::kernel);
                let w = rng.whole(conv.output * kt * kf * conv.input);
                let expected = direct(&x, conv, &w);
                assert_eq!([expected.time, expected.bins], [time * upsampling(conv.axes[0]), bins * upsampling(conv.axes[1])]);
                assert!(expected.data.iter().any(|&y| y != 0.0));
                assert_eq!(conv_by_columns(&x, conv, &conv.pack(&w)), expected, "{conv:?}");
            }
        }
    }

    fn upsampling(axis: Axis) -> usize {
        match axis {
            Axis::Conv { .. } | Axis::Flipped { .. } => 1,
            Axis::Up { stride } => stride,
        }
    }

    #[test]
    fn transposed_taps_match_the_phase_table() {
        // Output `i * s + phase` of stride s reads kernel index k from input
        // `i + offset`: (phase, [(offset, k)]).
        let cases: [(usize, &[(usize, [(i32, usize); 2])]); 2] = [
            (2, &[(0, [(-1, 3), (0, 1)]), (1, [(0, 2), (1, 0)])]),
            (4, &[(0, [(-1, 6), (0, 2)]), (1, [(-1, 7), (0, 3)]), (2, [(0, 4), (1, 0)]), (3, [(0, 5), (1, 1)])]),
        ];
        for (stride, phases) in cases {
            let axis = Axis::Up { stride };
            assert_eq!((axis.kernel(), axis.taps()), (2 * stride, 2));
            for &(phase, taps) in phases {
                // The column that produces output `phase` of input 0.
                let at = phase + axis.crop();
                let (column, row) = (at / stride, at % stride);
                let found: [(i32, usize); 2] = [0, 1].map(|tap| {
                    ((column + tap) as i32 - axis.pad() as i32, axis.kernel_index(tap, row).unwrap())
                });
                assert_eq!(found, taps, "stride {stride} phase {phase}");
            }
        }
    }

    #[test]
    fn snake_parameters_follow_their_axis() {
        // sin(pi / 2)^2 = 1 and sin(pi)^2 = 0.
        let half_pi = std::f32::consts::FRAC_PI_2;
        assert!((snake(half_pi, 1.0, 0.25) - (half_pi + 0.25)).abs() < 1e-6);
        assert!((snake(half_pi, 2.0, 0.25) - half_pi).abs() < 1e-6);
        assert!((snake(-0.5, 3.0, 2.0) - (-0.5 + 2.0 * 1.5f32.sin().powi(2))).abs() < 1e-6);
        // 1D: parameters by channel of [time][channel].
        let mut x = vec![1.0, 1.0, 2.0, 2.0];
        snake_rows(&mut x, &[1.0, 0.5], &[1.0, 3.0]);
        let y = |x: f32, a: f32, b: f32| x + b * (a * x).sin().powi(2);
        assert!(max_err(&x, &[y(1.0, 1.0, 1.0), y(1.0, 0.5, 3.0), y(2.0, 1.0, 1.0), y(2.0, 0.5, 3.0)]) < 1e-6);
        // 2D: parameters by bin, shared by every channel and frame.
        let mut field = Field::zeros(2, 2, 3);
        field.data.fill(0.7);
        let (alpha, inverse_beta) = ([0.5, 1.0, 2.0], [1.0, 2.0, 0.0]);
        snake_rows(&mut field.data, &alpha, &inverse_beta);
        for row in field.data.chunks_exact(3) {
            assert!(max_err(row, &[y(0.7, 0.5, 1.0), y(0.7, 1.0, 2.0), 0.7]) < 1e-6);
        }
    }

    #[test]
    fn inverse_fft_matches_the_dft() {
        let mut rng = Rng(5);
        for n in [2, 8, 64] {
            let x: Vec<Complex> = (0..n).map(|_| Complex { re: rng.next().into(), im: rng.next().into() }).collect();
            let mut y = x.clone();
            InverseFft::new(n).run(&mut y);
            for (t, y) in y.iter().enumerate() {
                let (mut re, mut im) = (0.0, 0.0);
                for (k, x) in x.iter().enumerate() {
                    let (s, c) = (std::f64::consts::TAU * (k * t % n) as f64 / n as f64).sin_cos();
                    re += x.re * c - x.im * s;
                    im += x.re * s + x.im * c;
                }
                assert!((re - y.re).abs() < 1e-12 && (im - y.im).abs() < 1e-12, "n {n} t {t}");
            }
        }
    }

    /// `torch.stft(center=True, pad_mode="reflect")` of one channel, as
    /// `[re|im][frames][n_fft / 2 + 1]`.
    fn stft(x: &[f32], n: usize, hop: usize) -> Vec<f32> {
        let istft = StereoIstft::new(n, hop);
        let frames = 1 + x.len() / hop;
        let bins = n / 2 + 1;
        let mut out = vec![0.0; 2 * frames * bins];
        for frame in 0..frames {
            let mut buf: Vec<Complex> = (0..n).map(|i| {
                let at = (frame * hop + i) as isize - (n / 2) as isize;
                let last = x.len() as isize - 1;
                let at = if at < 0 { -at } else if at > last { 2 * last - at } else { at };
                Complex { re: f64::from(x[at as usize]) * istft.window[i], im: 0.0 }
            }).collect();
            // The forward transform of a real signal is the conjugate of the
            // unscaled inverse.
            istft.fft.run(&mut buf);
            for k in 0..bins {
                out[frame * bins + k] = buf[k].re as f32;
                out[(frames + frame) * bins + k] = -buf[k].im as f32;
            }
        }
        out
    }

    #[test]
    fn stft_round_trip_reconstructs_stereo() {
        let samples = 20 * FLASH_HOP + 137;
        let mut rng = Rng(3);
        let tone = |i: usize, hz: f64| (std::f64::consts::TAU * hz * i as f64 / 48_000.0).sin() as f32;
        let left: Vec<f32> = (0..samples).map(|i| {
            0.4 * tone(i, 55.0) + 0.3 * tone(i, 997.0) + 0.2 * tone(i, 15_000.0) + if i % 3001 == 7 { 0.9 } else { 0.0 }
        }).collect();
        let right = rng.vec(samples, 0.8);
        let spectra = [&left, &right].map(|x| stft(x, FLASH_FFT_SIZE, FLASH_HOP));
        let pcm = StereoIstft::new(FLASH_FFT_SIZE, FLASH_HOP).run([&spectra[0], &spectra[1]], FLASH_BINS + 1, samples).unwrap();
        let expected: Vec<f32> = left.iter().zip(&right).flat_map(|(&l, &r)| [l, r]).collect();
        let err = max_err(&pcm, &expected);
        assert!(err < 1e-6, "round trip error {err}");
    }

    #[test]
    fn istft_places_a_single_bin() {
        // One frame holding bin k = 3: 2 / n * (re cos - im sin) under the
        // window, divided by the window squared.
        let (n, hop) = (64, 16);
        let mut left = vec![0.0; n];
        (left[3], left[n / 2 + 3]) = (5.0, -2.0);
        // DC and imaginary DC: only the real part counts.
        let mut right = vec![0.0; n];
        (right[0], right[n / 2]) = (6.4, 100.0);
        let istft = StereoIstft::new(n, hop);
        let pcm = istft.run([&left, &right], n / 2, 24).unwrap();
        for (i, y) in pcm.chunks_exact(2).enumerate() {
            let at = i + n / 2;
            let w = 0.5 - 0.5 * (std::f64::consts::TAU * at as f64 / n as f64).cos();
            let (s, c) = (std::f64::consts::TAU * 3.0 * at as f64 / n as f64).sin_cos();
            assert!((f64::from(y[0]) - 2.0 / n as f64 * (5.0 * c + 2.0 * s) / w).abs() < 1e-6);
            assert!((f64::from(y[1]) - 0.1 / w).abs() < 1e-6);
        }
        assert!(istft.run([&left, &right[1..]], n / 2, 24).is_err());
        assert!(istft.run([&left, &right], n / 2, n / 2 + 1).is_err());
    }

    #[test]
    fn chunks_cover_every_frame_once() {
        for frames in [1, 127, 128, 129, 223, 224, 225, 300, 15_000] {
            let chunks = FLASH_CHUNKS.chunks(frames).unwrap();
            let mut position = 0;
            for (i, c) in chunks.iter().enumerate() {
                assert_eq!(c.input.len(), frames.min(128));
                assert_eq!(c.emit.start, position);
                assert!(!c.emit.is_empty() && c.emit.end <= c.input.end);
                // Every cut keeps half the overlap as context.
                assert!(c.emit.start == 0 || c.emit.start - c.input.start >= 16);
                assert!(c.emit.end == frames || c.input.end - c.emit.end == 16);
                assert_eq!(i + 1 == chunks.len(), c.emit.end == frames);
                position = c.emit.end;
            }
        }
        assert!(FLASH_CHUNKS.chunks(0).unwrap().is_empty());
        for (chunk, overlap) in [(0, 0), (8, 8), (8, 9)] {
            assert!(ChunkPlan { chunk, overlap }.chunks(20).is_err());
        }
        let chunk = |input, emit| DecodeChunk { input, emit };
        assert_eq!(FLASH_CHUNKS.chunks(225).unwrap(), [chunk(0..128, 0..112), chunk(96..224, 112..208), chunk(97..225, 208..225)]);
    }

    /// Every STFT frame depends on its own latent alone, so a cut with enough
    /// context must reproduce an unchunked decode.
    #[derive(Default)]
    struct LocalNetwork {
        calls: usize,
    }

    impl SpecNetwork for LocalNetwork {
        fn latent_channels(&self) -> usize {
            2
        }

        fn spectra(&mut self, latents: &[f32], _: &mut dyn FnMut() -> bool) -> Result<[Vec<f32>; 2]> {
            self.calls += 1;
            let frames = latents.len() / 2 * STFT_PER_LATENT;
            Ok([0, 1].map(|side| {
                let mut s = vec![0.0; 2 * frames * FLASH_BINS];
                for t in 0..frames {
                    let v = latents[t / STFT_PER_LATENT * 2 + side] * 500.0;
                    for k in [2, 40, 700] {
                        s[t * FLASH_BINS + k + t % STFT_PER_LATENT] = v;
                        s[(frames + t) * FLASH_BINS + k] = -v;
                    }
                }
                s
            }))
        }
    }

    fn collect(network: &mut dyn SpecNetwork, plan: ChunkPlan, latents: &[f32]) -> Vec<f32> {
        let mut pcm = Vec::new();
        decode_stream(network, plan, latents, &mut never(), &mut |part| {
            pcm.extend_from_slice(part.samples);
            Ok(())
        }).unwrap();
        pcm
    }

    #[test]
    fn chunk_seams_are_inaudible_and_cancellation_stops() {
        let latents = Rng(9).vec(2 * 150, 1.0);
        let whole = collect(&mut LocalNetwork::default(), ChunkPlan { chunk: 150, overlap: 0 }, &latents);
        let chunked = collect(&mut LocalNetwork::default(), FLASH_CHUNKS, &latents);
        assert_eq!(whole.len(), 150 * FLASH_SAMPLES_PER_LATENT * 2);
        assert!(whole.iter().any(|x| x.abs() > 0.1));
        assert!(max_err(&whole, &chunked) < 1e-6);

        // Two chunks, each polled before the network, after it and, with the
        // samples ready, before `emit`. The network itself ignores the hook.
        for (poll, calls, emits) in [(1, 0, 0), (2, 1, 0), (3, 1, 0), (4, 1, 1), (5, 2, 1), (6, 2, 1), (7, 2, 2)] {
            let mut network = LocalNetwork::default();
            let (mut polls, mut emitted) = (0, 0);
            let result = decode_stream(&mut network, FLASH_CHUNKS, &latents, &mut || { polls += 1; polls >= poll }, &mut |part| {
                assert_eq!((part.chunk, part.chunks), (emitted, 2));
                emitted += 1;
                Ok(())
            });
            assert_eq!((network.calls, emitted), (calls, emits), "cancelled at poll {poll}");
            match result {
                Err(DiffusionError::Cancelled) => assert!(poll < 7),
                result => assert!(poll == 7 && result.is_ok()),
            }
        }
    }

    /// Returns `value` in every bin, for any number of channels.
    struct ConstantNetwork {
        channels: usize,
        value: f32,
    }

    impl SpecNetwork for ConstantNetwork {
        fn latent_channels(&self) -> usize {
            self.channels
        }

        fn spectra(&mut self, latents: &[f32], _: &mut dyn FnMut() -> bool) -> Result<[Vec<f32>; 2]> {
            let side = vec![self.value; latents.len() / self.channels * STFT_PER_LATENT * 2 * FLASH_BINS];
            Ok([side.clone(), side])
        }
    }

    #[test]
    fn invalid_runs_fail_without_samples() {
        let run = |channels, value, plan, latents: &[f32]| {
            decode_stream(&mut ConstantNetwork { channels, value }, plan, latents, &mut never(), &mut |_| panic!("emitted"))
                .map_err(|error| format!("{error:?}"))
        };
        let error = |channels, value, plan| run(channels, value, plan, &[0.0; 4]).unwrap_err();
        assert!(error(0, 0.0, FLASH_CHUNKS).contains("no latent channels"));
        assert!(error(3, 0.0, FLASH_CHUNKS).contains("3-channel frames"));
        assert!(error(2, 0.0, ChunkPlan { chunk: 0, overlap: 0 }).contains("cannot overlap"));
        assert!(error(2, 0.0, ChunkPlan { chunk: 4, overlap: 4 }).contains("cannot overlap"));
        assert!(error(2, f32::NAN, FLASH_CHUNKS).contains("not finite"));
        assert!(error(2, f32::INFINITY, FLASH_CHUNKS).contains("not finite"));
        assert_eq!(run(2, 0.0, FLASH_CHUNKS, &[]), Ok(()));
    }

    #[test]
    fn empty_latents_decode_to_no_samples() {
        let file = write_checkpoint("empty", &MINI.weights());
        let decoder = AceFlashDecoder::load(&file.0).unwrap();
        // Succeeds on a machine without a graph device too.
        assert!(decoder.decode(&[], &mut never()).unwrap().is_empty());
        decoder.decode_stream(&[], &mut never(), &mut |_| panic!("emitted")).unwrap();
        assert!(decoder.decode(&[0.0; 3], &mut never()).is_err());
        let sides = CpuSpecNetwork::new(&decoder.weights).unwrap().spectra(&[], &mut never()).unwrap();
        assert!(sides.iter().all(Vec::is_empty));
    }

    #[test]
    fn nonfinite_weights_are_refused() {
        let specs = MINI.weights();
        let (first, last) = (&specs[0].name, &specs[specs.len() - 1].name);
        assert!(first.ends_with(".bias") && last.ends_with(".inverse_beta"));
        for (tag, name, value) in [("nan", first, f32::NAN), ("inf", last, f32::INFINITY)] {
            let file = write_checkpoint(tag, &specs);
            let mut bytes = std::fs::read(&file.0).unwrap();
            let at = if name == first {
                8 + u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize
            } else {
                bytes.len() - 4
            };
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
            std::fs::write(&file.0, bytes).unwrap();
            let weights = SpecDecoderWeights::load(&file.0).unwrap();
            let error = format!("{:?}", CpuSpecNetwork::new(&weights).err().unwrap());
            assert!(error.contains(&format!("{name} is not finite")), "{error}");
            for precision in [FlashDecoderPrecision::F16, FlashDecoderPrecision::F32] {
                let packed = pack_weights(&specs, precision, &|name| weights.read(name), &mut |_, _| Ok(()));
                assert!(format!("{packed:?}").contains(&format!("{name} is not finite")), "{packed:?}");
            }
        }
    }

    pub(crate) struct TempFile(pub(crate) std::path::PathBuf);

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    pub(crate) fn write_checkpoint(tag: &str, specs: &[WeightSpec]) -> TempFile {
        let mut rng = Rng(77);
        let (mut header, mut data) = (Vec::new(), Vec::new());
        for spec in specs {
            let n: usize = spec.shape.iter().product();
            let values: Vec<f32> = if spec.name.ends_with(".alpha") {
                rng.vec(n, 0.5).iter().map(|x| 1.0 + x).collect()
            } else if spec.name.ends_with(".inverse_beta") {
                rng.vec(n, 0.2).iter().map(|x| 0.3 + x).collect()
            } else if let [_] = spec.shape[..] {
                rng.vec(n, 0.05)
            } else {
                // Unit gain for independent inputs.
                rng.vec(n, (3.0 * spec.shape[0] as f32 / n as f32).sqrt())
            };
            let start = data.len();
            data.extend_from_slice(bytes_f32(&values));
            header.push(format!("\"{}\":{{\"dtype\":\"F32\",\"shape\":{:?},\"data_offsets\":[{start},{}]}}", spec.name, spec.shape, data.len()));
        }
        let header = format!("{{{}}}", header.join(","));
        let path = std::env::temp_dir().join(format!("ace_flash_decoder_{tag}_{}.safetensors", std::process::id()));
        let mut file = (header.len() as u64).to_le_bytes().to_vec();
        file.extend_from_slice(header.as_bytes());
        file.extend_from_slice(&data);
        std::fs::write(&path, file).unwrap();
        TempFile(path)
    }

    const REAL: SpecDecoderShape = SpecDecoderShape { width: 128, latent_channels: 128 };
    const MINI: SpecDecoderShape = SpecDecoderShape { width: 4, latent_channels: 8 };

    #[test]
    fn checkpoint_header_is_checked() {
        let real = REAL.weights();
        assert_eq!(real.len(), 76);
        let shape = |name: &str| real.iter().find(|s| s.name == name).unwrap().shape.clone();
        assert_eq!(shape("bottleneck_block.conv2.weight"), [8192, 8192]);
        assert_eq!(shape("decoder_stream.4.transposed_conv.weight"), [256, 3, 8, 256]);
        assert_eq!(shape("decoder_stream.6.conv1.weight"), [128, 3, 3, 256]);
        assert_eq!(shape("decoder_stream.6.act.alpha"), [1024]);
        assert_eq!(shape("output_conv.weight"), [2, 7, 7, 128]);

        let specs = MINI.weights();
        let good = write_checkpoint("good", &specs);
        assert_eq!(SpecDecoderWeights::load(&good.0).unwrap().shape(), MINI);
        let error = |tag: &str, specs: &[WeightSpec]| {
            let file = write_checkpoint(tag, specs);
            let error = SpecDecoderWeights::load(&file.0).err().unwrap();
            format!("{error:?}")
        };
        let at = specs.iter().position(|s| s.name == "decoder_stream.2.transposed_conv.weight").unwrap();
        let mut missing = specs.clone();
        missing.remove(at);
        assert!(error("missing", &missing).contains("missing tensor decoder_stream.2.transposed_conv.weight"));
        let mut swapped = specs.clone();
        swapped[at].shape.swap(1, 2);
        assert!(error("swapped", &swapped).contains("decoder_stream.2.transposed_conv.weight"));
        let mut extra = specs.clone();
        extra.push(WeightSpec { name: "drafter.bias".into(), shape: vec![1], kind: WeightKind::Vector });
        assert!(error("extra", &extra).contains("drafter.bias"));
    }

    /// The device to test on. Only a build without CUDA off macOS has nothing
    /// to compare; a device that is built in or asked for has to start.
    fn device() -> Option<DeviceRuntime> {
        match DeviceRuntime::new() {
            Ok(runtime) => Some(runtime),
            Err(error) => {
                let text = format!("{error:?}");
                assert!(
                    !cfg!(target_os = "macos")
                        && text.contains("no compiled-graph device available")
                        && text.contains("CUDA llama executor is not compiled into this build"),
                    "the graph device does not start: {text}"
                );
                eprintln!("no graph device: {text}");
                None
            }
        }
    }

    fn graph_conv(runtime: &DeviceRuntime, x: &Field, conv: Conv2, w: &[f32], bias: &[f32], precision: FlashDecoderPrecision, im2col_bytes: usize) -> Result<Vec<f32>> {
        let specs = [
            WeightSpec { name: "c.bias".into(), shape: vec![conv.output], kind: WeightKind::Vector },
            WeightSpec { name: "c.weight".into(), shape: vec![], kind: WeightKind::Conv(conv) },
        ];
        let device = runtime.device();
        let (mut ctx, ids) = weight_context(&specs, precision, device, padded(x.data.len() * 4)).unwrap();
        let input = leaf(&mut ctx, TensorType::F32, &[x.bins as i64, x.time as i64, x.channels as i64]).unwrap();
        let output = Builder { ctx: &mut ctx, ids: &ids, device, im2col_bytes, early: Vec::new() }.conv(input, "c", conv).unwrap();
        let graph = ordered_graph(&ctx, &[], output).unwrap();
        let read = |name: &str| Ok(if name == "c.bias" { bias.to_vec() } else { w.to_vec() });
        if device == GraphDevice::Cuda {
            pack_weights(&specs, precision, &read, &mut |name, bytes| ctx.write_tensor_data(ids[name], bytes).map_err(DiffusionError::model))?;
        }
        let session = compile(runtime, &ctx, &[(&graph, &[output])])?.remove(0);
        if device == GraphDevice::Metal {
            pack_weights(&specs, precision, &read, &mut |name, bytes| write_metal_tensor(&session, &ctx, ids[name], bytes))?;
        }
        Pass { session, input, output }.run(&ctx, &x.data)
    }

    #[test]
    fn device_convolutions_match_the_definition() {
        let Some(runtime) = device() else { return };
        let mut rng = Rng(21);
        // 3 channels stay below the matrix kernel's row length in most shapes,
        // 16 are above it. One byte of scratch forces single-column strips.
        for (input, output) in [(3, 5), (16, 24)] {
            for conv in convolutions(input, output) {
                let mut x = Field::zeros(input, 6, 32);
                x.data = rng.whole(x.data.len());
                let [kt, kf] = conv.axes.map(Axis::kernel);
                let w = rng.whole(output * kt * kf * input);
                let bias = rng.whole(output);
                let mut expected = direct(&x, conv, &w);
                expected.add_bias(&bias);
                let strip_bytes = conv.column_len() * conv.axes[1].columns(x.bins) * 4 * 4;
                let f16 = [LIMITS.im2col_bytes, strip_bytes, 1].map(|bytes| (FlashDecoderPrecision::F16, bytes));
                for (precision, im2col_bytes) in f16.into_iter().chain([(FlashDecoderPrecision::F32, strip_bytes)]) {
                    // Whole numbers survive half precision, so even the half
                    // GEMM has to be exact.
                    let y = graph_conv(&runtime, &x, conv, &w, &bias, precision, im2col_bytes).unwrap();
                    assert_eq!(max_err(&y, &expected.data), 0.0, "{conv:?} {precision:?} scratch {im2col_bytes}");
                }
            }
        }
    }

    #[test]
    fn strips_cover_every_column_within_the_limit() {
        for conv in convolutions(1, 1) {
            let axis = conv.axes[0];
            for len in (2..=48).step_by(2) {
                for limit in 0..=axis.columns(len) {
                    let strips = axis.strips(len, limit);
                    let mut position = 0;
                    for strip in &strips {
                        assert_eq!(strip.cols.start, position);
                        assert!(strip.skip + strip.cols.len() <= strip.written && strip.rows.end <= len);
                        assert!(strip.written <= limit || strip.cols.len() == 1, "{axis:?} {len} {limit}: {strip:?}");
                        position = strip.cols.end;
                    }
                    assert_eq!(position, axis.columns(len));
                }
            }
        }
    }

    #[test]
    fn full_size_plan_stays_within_memory() {
        assert_eq!(ChunkPlan { chunk: LIMITS.tail_window, overlap: 2 * TAIL_REACH }.chunks(512).unwrap().len(), 3);
        let runtime = device();
        // Songs just under and over one tail window, then a full chunk.
        for frames in [45, 46, 47, FLASH_CHUNKS.chunk] {
            for device in [GraphDevice::Metal, GraphDevice::Cuda] {
                let g = Graphs::new(REAL, frames, FlashDecoderPrecision::F16, device, LIMITS).unwrap();
                let columns: Vec<usize> = g.ctx.tensors().iter().filter(|t| t.op == Op::Im2col).map(|t| t.nbytes()).collect();
                let widest = columns.iter().copied().max().unwrap();
                eprintln!("{frames} frames on {device:?}: {} Im2col, widest {widest} bytes", columns.len());
                assert!(columns.iter().all(|&bytes| bytes <= 256 << 20), "{frames} frames on {device:?}: {widest}");
                let (GraphDevice::Metal, Some(DeviceRuntime::Metal(runtime))) = (device, &runtime) else { continue };
                let weights: usize = g.ids.values().map(|&id| g.ctx.tensor(id).unwrap().nbytes()).sum();
                let arenas = g.passes.each_ref().map(|(graph, ..)| plan_metal(&g.ctx, graph, runtime).unwrap().main_buffer_size);
                eprintln!("{frames} frames: weights {weights}, arenas {arenas:?} bytes");
                assert!(weights < 480_000_000, "{weights}");
                assert!(arenas.iter().all(|&bytes| bytes <= 2_500_000_000), "{frames} frames: {arenas:?}");
            }
        }
    }

    #[test]
    fn mini_decoder_matches_the_reference_across_chunks() {
        let file = write_checkpoint("mini", &MINI.weights());
        let weights = SpecDecoderWeights::load(&file.0).unwrap();
        let plan = ChunkPlan { chunk: 8, overlap: 4 };
        let latents = Rng(4).vec(14 * MINI.latent_channels, 1.5);
        let chunks = plan.chunks(14).unwrap();
        assert_eq!(chunks.len(), 3);
        let mut cpu = CpuSpecNetwork::new(&weights).unwrap();
        let first = &latents[..8 * MINI.latent_channels];
        let spectra = cpu.spectra(first, &mut never()).unwrap();
        let expected = collect(&mut cpu, plan, &latents);
        assert_eq!(expected.len(), 14 * FLASH_SAMPLES_PER_LATENT * 2);
        let rms = |x: &[f32]| (x.iter().map(|x| x * x).sum::<f32>() / x.len() as f32).sqrt();
        assert!(rms(&expected) > 1e-3 && max_err(&spectra[0], &spectra[1]) > 0.1);

        let Some(runtime) = device() else { return };
        // The 32 spectrum frames of a chunk fit one default window; windows of
        // 26 take three.
        let divided = Limits { im2col_bytes: 200_000, tail_window: 26 };
        assert_eq!(ChunkPlan { chunk: divided.tail_window, overlap: 2 * TAIL_REACH }.chunks(32).unwrap().len(), 3);
        for (precision, limits, tolerance) in [
            (FlashDecoderPrecision::F16, LIMITS, 1e-2),
            (FlashDecoderPrecision::F16, divided, 1e-2),
            (FlashDecoderPrecision::F32, divided, 1e-4),
        ] {
            let mut graph = GraphSpecNetwork::with_limits(&runtime, &weights, 8, precision, limits).unwrap();
            let allowed = [Op::None, Op::Im2col, Op::MulMat, Op::Upscale, Op::Concat, Op::Add, Op::Mul, Op::Sin, Op::Sqr,
                Op::Reshape, Op::View, Op::Permute, Op::Cont];
            assert!(graph.ctx.tensors().iter().all(|t| allowed.contains(&t.op)));
            let got = graph.spectra(first, &mut never()).unwrap();
            let pcm = collect(&mut graph, plan, &latents);
            let bins = max_err(&got[0], &spectra[0]).max(max_err(&got[1], &spectra[1])) / rms(&spectra[0]);
            let err = max_err(&pcm, &expected);
            eprintln!("{precision:?} {limits:?}: PCM error {err:.2e} of rms {:.2e}, bin error {bins:.2e} of rms", rms(&expected));
            assert!(err < tolerance && bins < tolerance, "{precision:?}: PCM error {err}, relative bin error {bins}");
            assert!(matches!(graph.spectra(first, &mut || true), Err(DiffusionError::Cancelled)));
            assert!(graph.spectra(&latents, &mut never()).is_err());
        }
    }
}
