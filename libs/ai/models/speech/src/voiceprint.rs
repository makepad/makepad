//! Speaker voiceprints: WeSpeaker ResNet34-LM (256-d) and a multi-sample
//! speaker gallery, on the CPU.
//!
//! The network sees `[frequency, time]` images, held here channels-last as
//! `[freq][time][channel]`. The checkpoint's `[out, freq, time, in]` filters
//! are then exactly the right-hand rows of a `patches x filters` product, so
//! every convolution is an im2col into one small patch buffer plus
//! `gemm_f32`. The stride-1 3x3 convolutions, nearly all of the work, go through
//! Winograd F(4x4, 3x3) instead: the same products, a quarter of the multiplies.
//! BatchNorm is already folded into the filters and biases.
//!
//! Front end, as in WeSpeaker's `compute_fbank`: Kaldi filterbank at 16-bit
//! sample scale, 25/10 ms Hamming frames with edges snipped, per-frame DC
//! removal, 0.97 pre-emphasis, 80 log-mel bins from 20 Hz to Nyquist, then the
//! per-utterance mean of every bin is subtracted.

#![forbid(unsafe_code)]

use makepad_ai_cpu_matrix::gemm_f32;
use makepad_ai_loader::formats::safetensors::{MlxDType, MlxSafetensorsHeader};
use makepad_micro_serde::{DeJson, JsonValue};
use std::cell::Cell;
use std::path::Path;

/// Sample rate [`VoiceprintEmbedder::embed`] expects.
pub const VOICEPRINT_SAMPLE_RATE: usize = 16_000;
/// Width of a voiceprint.
pub const VOICEPRINT_DIM: usize = 256;
/// Shortest clip that can be embedded (0.25 s).
pub const VOICEPRINT_MIN_SAMPLES: usize = VOICEPRINT_SAMPLE_RATE / 4;
/// Longest clip that can be embedded (60 s); embed a longer one in parts.
pub const VOICEPRINT_MAX_SAMPLES: usize = VOICEPRINT_SAMPLE_RATE * 60;

/// An L2-normalized speaker embedding.
pub type Voiceprint = [f32; VOICEPRINT_DIM];

/// Quietest accepted clip: RMS about its mean, full scale = 1 (-80 dBFS).
const SILENCE_RMS: f64 = 1e-4;
/// Least RMS of the mean-normalized log-mels. Below it every frame sounds the
/// same (a hum in step with the hop) and nothing is left to embed.
const FLAT_RMS: f64 = 1e-2;
/// Most working memory one embed may hold.
const MAX_SCRATCH_BYTES: usize = 256 << 20;

const MELS: usize = 80;
const FRAME: usize = 400;
const HOP: usize = 160;
const FFT: usize = 512;
const LAYERS: [usize; 4] = [3, 4, 6, 3];
const CHANNELS: [usize; 4] = [32, 64, 128, 256];
/// Frequency rows left after the three stride-2 stages.
const POOL_ROWS: usize = MELS / 8;
const POOL_DIM: usize = 2 * CHANNELS[3] * POOL_ROWS;
/// Output pixels, or Winograd tiles, per matrix product: whole tiles for
/// 16-lane matrix units, and buffers that stay in L2 for the widest layer.
const BATCH: usize = 64;

/// Mean and standard deviation pooling adds this to the variance.
const POOL_EPS: f32 = 1e-7;

// ---------------------------------------------------------------------------
// Filterbank
// ---------------------------------------------------------------------------

/// The nonzero run of one triangular mel filter.
#[derive(Clone, Copy)]
struct MelBand {
    first_bin: u16,
    len: u16,
    first_weight: u32,
}

/// Complete frames in a clip of at least one frame.
fn frame_count(samples: usize) -> usize {
    (samples - FRAME) / HOP + 1
}

struct Fbank {
    window: [f32; FRAME],
    /// `e^(-2 pi i k / FFT)` for the first half turn.
    twiddles: [(f32, f32); FFT / 2],
    bands: [MelBand; MELS],
    weights: Vec<f32>,
    re: [f32; FFT],
    im: [f32; FFT],
    power: [f32; FFT / 2],
}

impl Fbank {
    fn new() -> Self {
        use std::f64::consts::TAU;
        let mel = |hz: f64| 1127.0 * (1.0 + hz / 700.0).ln();
        let nyquist = VOICEPRINT_SAMPLE_RATE as f64 / 2.0;
        let (low, high) = (mel(20.0), mel(nyquist));
        let step = (high - low) / (MELS + 1) as f64;
        let mut weights = Vec::new();
        let bands = std::array::from_fn(|m| {
            let left = low + m as f64 * step;
            let first_weight = weights.len();
            let mut first_bin = 0;
            for bin in 0..FFT / 2 {
                let at = mel(bin as f64 * nyquist / (FFT / 2) as f64);
                let weight = ((at - left) / step).min((left + 2.0 * step - at) / step);
                if weight > 0.0 {
                    if weights.len() == first_weight {
                        first_bin = bin;
                    }
                    weights.push(weight as f32);
                }
            }
            MelBand {
                first_bin: first_bin as u16,
                len: (weights.len() - first_weight) as u16,
                first_weight: first_weight as u32,
            }
        });
        Self {
            window: std::array::from_fn(|i| {
                (0.54 - 0.46 * (TAU * i as f64 / (FRAME - 1) as f64).cos()) as f32
            }),
            twiddles: std::array::from_fn(|k| {
                let (sin, cos) = (-TAU * k as f64 / FFT as f64).sin_cos();
                (cos as f32, sin as f32)
            }),
            bands,
            weights,
            re: [0.0; FFT],
            im: [0.0; FFT],
            power: [0.0; FFT / 2],
        }
    }

    /// Mean-normalized log-mels of `pcm` as `[mel][frame]`; returns the frames.
    fn compute(&mut self, pcm: &[f32], out: &mut Vec<f32>) -> usize {
        let frames = frame_count(pcm.len());
        out.resize(MELS * frames, 0.0);
        for (t, samples) in pcm.windows(FRAME).step_by(HOP).enumerate() {
            self.power_spectrum(samples);
            for (m, band) in self.bands.iter().enumerate() {
                let bins = &self.power[band.first_bin as usize..][..band.len as usize];
                let weights = &self.weights[band.first_weight as usize..][..band.len as usize];
                let energy: f32 = bins.iter().zip(weights).map(|(p, w)| p * w).sum();
                out[m * frames + t] = energy.max(f32::EPSILON).ln();
            }
        }
        for row in out.chunks_exact_mut(frames) {
            let mean = (row.iter().map(|&v| v as f64).sum::<f64>() / frames as f64) as f32;
            for v in row {
                *v -= mean;
            }
        }
        frames
    }

    /// The Nyquist bin is left out: every mel filter is zero there.
    fn power_spectrum(&mut self, samples: &[f32]) {
        let mean = samples.iter().sum::<f32>() / FRAME as f32;
        // Pre-emphasis repeats the first sample as its own predecessor.
        let mut previous = samples[0] - mean;
        self.re.fill(0.0);
        self.im.fill(0.0);
        for ((dst, &sample), window) in self.re.iter_mut().zip(samples).zip(&self.window) {
            let sample = sample - mean;
            *dst = (sample - 0.97 * previous) * window * 32768.0;
            previous = sample;
        }
        self.fft();
        for ((dst, re), im) in self.power.iter_mut().zip(&self.re).zip(&self.im) {
            *dst = re * re + im * im;
        }
    }

    /// In-place forward radix-2 transform of `re + i im`.
    fn fft(&mut self) {
        for i in 0..FFT {
            let j = i.reverse_bits() >> (usize::BITS - FFT.trailing_zeros());
            if i < j {
                self.re.swap(i, j);
                self.im.swap(i, j);
            }
        }
        let mut half = 1;
        while half < FFT {
            let stride = FFT / (2 * half);
            for (re, im) in self.re.chunks_exact_mut(2 * half).zip(self.im.chunks_exact_mut(2 * half)) {
                let (re_a, re_b) = re.split_at_mut(half);
                let (im_a, im_b) = im.split_at_mut(half);
                for k in 0..half {
                    let (cos, sin) = self.twiddles[k * stride];
                    let r = re_b[k] * cos - im_b[k] * sin;
                    let i = re_b[k] * sin + im_b[k] * cos;
                    re_b[k] = re_a[k] - r;
                    im_b[k] = im_a[k] - i;
                    re_a[k] += r;
                    im_a[k] += i;
                }
            }
            half *= 2;
        }
    }
}

// ---------------------------------------------------------------------------
// Network
// ---------------------------------------------------------------------------

/// Frequency rows and time columns of an activation image.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Plane {
    rows: usize,
    cols: usize,
}

impl Plane {
    fn strided(self, stride: usize) -> Self {
        Self { rows: self.rows.div_ceil(stride), cols: self.cols.div_ceil(stride) }
    }
}

/// Winograd tile edges: 4 output pixels from 6 input pixels.
const TILE_OUT: usize = 4;
const TILE_IN: usize = 6;
const POINTS: usize = TILE_IN * TILE_IN;

/// A 3-tap filter at the six interpolation points 0, 1, -1, 2, -2, infinity.
const FILTER_POINTS: [[f64; 3]; TILE_IN] = [
    [1.0 / 4.0, 0.0, 0.0],
    [-1.0 / 6.0, -1.0 / 6.0, -1.0 / 6.0],
    [-1.0 / 6.0, 1.0 / 6.0, -1.0 / 6.0],
    [1.0 / 24.0, 1.0 / 12.0, 1.0 / 6.0],
    [1.0 / 24.0, -1.0 / 12.0, 1.0 / 6.0],
    [0.0, 0.0, 1.0],
];

/// Splits `N` consecutive lanes of `len` values.
fn lanes<const N: usize>(values: &[f32], len: usize) -> [&[f32]; N] {
    std::array::from_fn(|i| &values[i * len..][..len])
}

/// Six input lanes to the six interpolation points.
fn tile_forward(src: &[f32], dst: &mut [f32], len: usize) {
    let [a, b, c, d, e, f] = lanes::<TILE_IN>(src, len);
    let (p0, rest) = dst[..TILE_IN * len].split_at_mut(len);
    let (p1, rest) = rest.split_at_mut(len);
    let (p2, rest) = rest.split_at_mut(len);
    let (p3, rest) = rest.split_at_mut(len);
    let (p4, p5) = rest.split_at_mut(len);
    for i in 0..len {
        let (even, odd) = (e[i] - 4.0 * c[i], d[i] - 4.0 * b[i]);
        p1[i] = even + odd;
        p2[i] = even - odd;
        let (even, odd) = (e[i] - c[i], 2.0 * (d[i] - b[i]));
        p3[i] = even + odd;
        p4[i] = even - odd;
        p0[i] = 4.0 * a[i] - 5.0 * c[i] + e[i];
        p5[i] = 4.0 * b[i] - 5.0 * d[i] + f[i];
    }
}

/// Products at the six points back to four output lanes.
fn tile_inverse(src: &[f32], dst: &mut [f32], len: usize) {
    let [a, b, c, d, e, f] = lanes::<TILE_IN>(src, len);
    let (o0, rest) = dst[..TILE_OUT * len].split_at_mut(len);
    let (o1, rest) = rest.split_at_mut(len);
    let (o2, o3) = rest.split_at_mut(len);
    for i in 0..len {
        let (sum1, diff1) = (b[i] + c[i], b[i] - c[i]);
        let (sum2, diff2) = (d[i] + e[i], d[i] - e[i]);
        o0[i] = a[i] + sum1 + sum2;
        o1[i] = diff1 + 2.0 * diff2;
        o2[i] = sum1 + 4.0 * sum2;
        o3[i] = diff1 + 8.0 * diff2 + f[i];
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Filters {
    /// `[out, freq, time, in]`
    Direct,
    /// `[point, out, in]`, for Winograd tiles
    Tiled,
}

/// Square convolution with "same" padding.
struct Conv {
    filters: Filters,
    weight: Vec<f32>,
    bias: Vec<f32>,
    inputs: usize,
    kernel: usize,
    stride: usize,
}

impl Conv {
    fn load(source: &Weights, name: &str, [inputs, outputs, kernel, stride]: [usize; 4]) -> Result<Self, String> {
        Ok(Self {
            filters: Filters::Direct,
            weight: source.tensor(&format!("{name}.weight"), &[outputs, kernel, kernel, inputs])?,
            bias: source.tensor(&format!("{name}.bias"), &[outputs])?,
            inputs,
            kernel,
            stride,
        })
    }

    /// Moves a stride-1 3x3 convolution to Winograd tiles.
    fn tiled(mut self) -> Self {
        if self.filters == Filters::Tiled || self.kernel != 3 || self.stride != 1 {
            return self;
        }
        let (inputs, outputs) = (self.inputs, self.bias.len());
        let mut weight = vec![0.0; POINTS * outputs * inputs];
        for (point, matrix) in weight.chunks_exact_mut(outputs * inputs).enumerate() {
            let (by_row, by_col) = (FILTER_POINTS[point / TILE_IN], FILTER_POINTS[point % TILE_IN]);
            for (row, filter) in matrix.chunks_exact_mut(inputs).zip(self.weight.chunks_exact(9 * inputs)) {
                for (i, dst) in row.iter_mut().enumerate() {
                    let sum: f64 = (0..9)
                        .map(|tap| by_row[tap / 3] * by_col[tap % 3] * filter[tap * inputs + i] as f64)
                        .sum();
                    *dst = sum as f32;
                }
            }
        }
        self.weight = weight;
        self.filters = Filters::Tiled;
        self
    }

    /// Working values [`Self::forward`] needs, whatever the image size.
    fn buffer_len(&self) -> usize {
        let (inputs, outputs) = (self.inputs, self.bias.len());
        match self.filters {
            Filters::Direct => BATCH * self.kernel * self.kernel * inputs,
            Filters::Tiled => POINTS * (BATCH * (inputs + outputs) + 2 * inputs.max(outputs)),
        }
    }

    /// Convolves `x` into `out`; returns the size of `out`.
    fn forward(&self, x: &[f32], plane: Plane, buffer: &mut Vec<f32>, out: &mut Vec<f32>) -> Result<Plane, String> {
        let to = plane.strided(self.stride);
        out.resize(to.rows * to.cols * self.bias.len(), 0.0);
        if buffer.len() < self.buffer_len() {
            buffer.resize(self.buffer_len(), 0.0);
        }
        match self.filters {
            Filters::Direct => self.forward_direct(x, plane, to, buffer, out)?,
            Filters::Tiled => self.forward_tiled(x, plane, buffer, out)?,
        }
        Ok(to)
    }

    fn forward_tiled(&self, x: &[f32], plane: Plane, buffer: &mut [f32], out: &mut [f32]) -> Result<(), String> {
        let (inputs, outputs) = (self.inputs, self.bias.len());
        let widest = inputs.max(outputs);
        // Both as `[point][tile][channel]`, then two single tiles to work in.
        let (points, rest) = buffer.split_at_mut(POINTS * BATCH * inputs);
        let (products, rest) = rest.split_at_mut(POINTS * BATCH * outputs);
        let (tile, half) = rest.split_at_mut(POINTS * widest);

        let tiles = plane.strided(TILE_OUT);
        let total = tiles.rows * tiles.cols;
        for start in (0..total).step_by(BATCH) {
            let count = BATCH.min(total - start);
            let corner = |i: usize| ((start + i) / tiles.cols * TILE_OUT, (start + i) % tiles.cols * TILE_OUT);
            for i in 0..count {
                let (row, col) = corner(i);
                gather(x, plane, inputs, TILE_IN, (row, col), &mut tile[..POINTS * inputs]);
                tile_forward(tile, half, TILE_IN * inputs);
                for r in 0..TILE_IN {
                    let at = r * TILE_IN * inputs;
                    tile_forward(&half[at..], &mut tile[at..], inputs);
                }
                for (point, values) in tile[..POINTS * inputs].chunks_exact(inputs).enumerate() {
                    points[(point * count + i) * inputs..][..inputs].copy_from_slice(values);
                }
            }
            for point in 0..POINTS {
                gemm_f32(
                    &points[point * count * inputs..][..count * inputs],
                    &self.weight[point * outputs * inputs..][..outputs * inputs],
                    [count, outputs, inputs],
                    &mut products[point * count * outputs..][..count * outputs],
                )
                .map_err(|err| format!("voiceprint: convolution: {err:?}"))?;
            }
            for i in 0..count {
                for (point, values) in tile[..POINTS * outputs].chunks_exact_mut(outputs).enumerate() {
                    values.copy_from_slice(&products[(point * count + i) * outputs..][..outputs]);
                }
                tile_inverse(tile, half, TILE_IN * outputs);
                for r in 0..TILE_OUT {
                    tile_inverse(&half[r * TILE_IN * outputs..], &mut tile[r * TILE_OUT * outputs..], outputs);
                }
                let (row, col) = corner(i);
                let cols = TILE_OUT.min(plane.cols - col);
                for r in 0..TILE_OUT.min(plane.rows - row) {
                    let from = &tile[r * TILE_OUT * outputs..][..cols * outputs];
                    let to = &mut out[((row + r) * plane.cols + col) * outputs..][..cols * outputs];
                    for (to, from) in to.chunks_exact_mut(outputs).zip(from.chunks_exact(outputs)) {
                        for ((to, from), bias) in to.iter_mut().zip(from).zip(&self.bias) {
                            *to = from + bias;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn forward_direct(&self, x: &[f32], plane: Plane, to: Plane, patches: &mut [f32], out: &mut [f32]) -> Result<(), String> {
        let outputs = self.bias.len();
        let width = self.kernel * self.kernel * self.inputs;
        for (block, out) in out.chunks_mut(BATCH * outputs).enumerate() {
            let count = out.len() / outputs;
            let patches = &mut patches[..count * width];
            for (i, patch) in patches.chunks_exact_mut(width).enumerate() {
                let pixel = block * BATCH + i;
                let corner = (pixel / to.cols * self.stride, pixel % to.cols * self.stride);
                gather(x, plane, self.inputs, self.kernel, corner, patch);
            }
            gemm_f32(patches, &self.weight, [count, outputs, width], out)
                .map_err(|err| format!("voiceprint: convolution: {err:?}"))?;
            for pixel in out.chunks_exact_mut(outputs) {
                for (v, bias) in pixel.iter_mut().zip(&self.bias) {
                    *v += bias;
                }
            }
        }
        Ok(())
    }
}

/// Copies the `size` x `size` window of pixels that starts one pixel up and
/// left of `corner` (at `corner` for a single pixel), zero outside the image.
fn gather(x: &[f32], plane: Plane, channels: usize, size: usize, corner: (usize, usize), window: &mut [f32]) {
    let pad = usize::from(size > 1);
    let (row, col) = corner;
    // Window columns `skip..end` lie inside the image, from column `first` on.
    let skip = pad.saturating_sub(col);
    let first = col + skip - pad;
    let end = size.min(plane.cols + pad - col);
    let len = (end - skip) * channels;
    for (k, dst) in window.chunks_exact_mut(size * channels).enumerate() {
        let Some(r) = (row + k).checked_sub(pad).filter(|&r| r < plane.rows) else {
            dst.fill(0.0);
            continue;
        };
        let (before, rest) = dst.split_at_mut(skip * channels);
        let (inside, after) = rest.split_at_mut(len);
        before.fill(0.0);
        inside.copy_from_slice(&x[(r * plane.cols + first) * channels..][..len]);
        after.fill(0.0);
    }
}

struct Block {
    conv1: Conv,
    conv2: Conv,
    shortcut: Option<Conv>,
}

/// Activations and convolution buffers, kept between clips so a warm embed allocates nothing.
#[derive(Default)]
struct Scratch {
    x: Vec<f32>,
    hidden: Vec<f32>,
    residual: Vec<f32>,
    skip: Vec<f32>,
    buffer: Vec<f32>,
}

/// Values each buffer of one embed holds at its fullest.
#[derive(Clone, Copy, Debug, PartialEq)]
struct BufferSizes {
    mels: usize,
    x: usize,
    hidden: usize,
    residual: usize,
    skip: usize,
    buffer: usize,
}

impl BufferSizes {
    /// `None` when the total does not fit a `usize`.
    fn bytes(&self) -> Option<usize> {
        [self.mels, self.x, self.hidden, self.residual, self.skip, self.buffer]
            .into_iter()
            .try_fold(0usize, |sum, len| sum.checked_add(len))?
            .checked_mul(size_of::<f32>())
    }
}

/// Room for `len` values. A buffer that has to grow is freed first, so the old
/// and the new one never add up; its contents are lost.
fn reserve(values: &mut Vec<f32>, len: usize) -> Result<(), String> {
    if values.capacity() < len {
        *values = Vec::new();
        values.try_reserve_exact(len).map_err(|err| format!("voiceprint: no memory for this clip: {err}"))?;
    }
    Ok(())
}

impl Scratch {
    fn reserve(&mut self, sizes: &BufferSizes) -> Result<(), String> {
        // Every shortcut swaps these two; the image needs the larger one again.
        if self.x.capacity() < self.skip.capacity() {
            std::mem::swap(&mut self.x, &mut self.skip);
        }
        reserve(&mut self.x, sizes.x)?;
        reserve(&mut self.hidden, sizes.hidden)?;
        reserve(&mut self.residual, sizes.residual)?;
        reserve(&mut self.skip, sizes.skip)?;
        reserve(&mut self.buffer, sizes.buffer)
    }
}

fn relu(values: &mut [f32]) {
    for v in values {
        *v = v.max(0.0);
    }
}

impl Block {
    /// `x = relu(conv2(relu(conv1(x))) + shortcut(x))`
    fn forward(&self, s: &mut Scratch, plane: Plane) -> Result<Plane, String> {
        let to = self.conv1.forward(&s.x, plane, &mut s.buffer, &mut s.hidden)?;
        relu(&mut s.hidden);
        self.conv2.forward(&s.hidden, to, &mut s.buffer, &mut s.residual)?;
        if let Some(shortcut) = &self.shortcut {
            shortcut.forward(&s.x, plane, &mut s.buffer, &mut s.skip)?;
            std::mem::swap(&mut s.x, &mut s.skip);
        }
        for (x, residual) in s.x.iter_mut().zip(&s.residual) {
            *x = (*x + residual).max(0.0);
        }
        Ok(to)
    }
}

struct Weights {
    header: MlxSafetensorsHeader,
    /// Tensors read so far; the network reads each one once.
    seen: Cell<usize>,
}

impl Weights {
    /// A finite F32 tensor of exactly this shape.
    fn tensor(&self, name: &str, shape: &[usize]) -> Result<Vec<f32>, String> {
        let entry = self.header.tensor(name).ok_or_else(|| format!("voiceprint: missing tensor {name}"))?;
        if entry.dtype != MlxDType::F32 {
            return Err(format!("voiceprint: {name} is {:?}, expected F32", entry.dtype));
        }
        if !entry.shape.iter().copied().eq(shape.iter().map(|&d| d as u64)) {
            return Err(format!("voiceprint: {name} has shape {:?}, expected {shape:?}", entry.shape));
        }
        let bytes = self.header.read_tensor_bytes(name).map_err(|err| format!("voiceprint: {err}"))?;
        let values: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|&b| f32::from_le_bytes(b)).collect();
        if !values.iter().all(|v| v.is_finite()) {
            return Err(format!("voiceprint: {name} holds a non-finite value"));
        }
        self.seen.set(self.seen.get() + 1);
        Ok(values)
    }

    /// A tensor nobody read means another network than this one.
    fn all_read(&self) -> Result<(), String> {
        let (seen, stored) = (self.seen.get(), self.header.tensors.len());
        if seen != stored {
            return Err(format!("voiceprint: the checkpoint holds {stored} tensors, expected {seen}"));
        }
        Ok(())
    }
}

fn check_config(text: &str) -> Result<(), String> {
    let config = JsonValue::deserialize_json_strict(text).map_err(|err| format!("voiceprint: config.json: {err:?}"))?;
    let model = config.get("model_type").and_then(|v| v.as_str());
    if model != Some("wespeaker-resnet34-lm") {
        return Err(format!("voiceprint: config.json: unsupported model_type {model:?}"));
    }
    for (key, expected) in [
        ("sample_rate", VOICEPRINT_SAMPLE_RATE),
        ("n_mels", MELS),
        ("embedding_dim", VOICEPRINT_DIM),
        ("pooling_output_dim", POOL_DIM),
    ] {
        let value = config.get(key).and_then(|v| v.as_i64());
        if value != Some(expected as i64) {
            return Err(format!("voiceprint: config.json: {key} is {value:?}, expected {expected}"));
        }
    }
    for (key, expected) in [("layers", LAYERS), ("channels", CHANNELS)] {
        let matches = matches!(config.get(key), Some(JsonValue::Array(values))
            if values.iter().map(|v| v.as_i64()).eq(expected.iter().map(|&v| Some(v as i64))));
        if !matches {
            return Err(format!("voiceprint: config.json: {key} must be {expected:?}"));
        }
    }
    Ok(())
}

/// The checkpoint, every convolution as stored.
struct Network {
    stem: Conv,
    blocks: Vec<Block>,
    /// `[VOICEPRINT_DIM, POOL_DIM]`
    embedding: Vec<f32>,
    embedding_bias: Vec<f32>,
}

/// Turns a mono 16 kHz clip into a [`Voiceprint`].
///
/// Working memory grows with the longest clip seen (about 4 MB per second of
/// audio, so at most 256 MiB) and is reused: an embed no longer than an earlier
/// one allocates nothing.
pub struct VoiceprintEmbedder {
    fbank: Fbank,
    network: Network,
    mels: Vec<f32>,
    pooled: Vec<f32>,
    scratch: Scratch,
}

impl Network {
    fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join("config.json");
        let config = std::fs::read_to_string(&path).map_err(|err| format!("voiceprint: {}: {err}", path.display()))?;
        check_config(&config)?;
        let header = MlxSafetensorsHeader::load(dir.join("model.safetensors")).map_err(|err| format!("voiceprint: {err}"))?;
        let source = Weights { header, seen: Cell::new(0) };

        let stem = Conv::load(&source, "conv1", [1, CHANNELS[0], 3, 1])?;
        let mut blocks = Vec::with_capacity(LAYERS.iter().sum());
        let mut inputs = CHANNELS[0];
        for (layer, (&count, &outputs)) in LAYERS.iter().zip(&CHANNELS).enumerate() {
            for index in 0..count {
                let name = format!("layer{}.{index}", layer + 1);
                let stride = if layer > 0 && index == 0 { 2 } else { 1 };
                blocks.push(Block {
                    conv1: Conv::load(&source, &format!("{name}.conv1"), [inputs, outputs, 3, stride])?,
                    conv2: Conv::load(&source, &format!("{name}.conv2"), [outputs, outputs, 3, 1])?,
                    shortcut: if stride == 1 { None } else {
                        Some(Conv::load(&source, &format!("{name}.shortcut"), [inputs, outputs, 1, stride])?)
                    },
                });
                inputs = outputs;
            }
        }
        let embedding = source.tensor("embedding.weight", &[VOICEPRINT_DIM, POOL_DIM])?;
        let embedding_bias = source.tensor("embedding.bias", &[VOICEPRINT_DIM])?;
        source.all_read()?;
        Ok(Self { stem, blocks, embedding, embedding_bias })
    }

    /// What a clip of `cols` frames needs; `None` when that overflows.
    fn buffer_sizes(&self, cols: usize) -> Option<BufferSizes> {
        let values = |plane: Plane, channels: usize| plane.rows.checked_mul(plane.cols)?.checked_mul(channels);
        let mut plane = Plane { rows: MELS, cols };
        let image = values(plane, self.stem.bias.len())?;
        let mut sizes =
            BufferSizes { mels: values(plane, 1)?, x: image, hidden: 0, residual: 0, skip: 0, buffer: self.stem.buffer_len() };
        for block in &self.blocks {
            plane = plane.strided(block.conv1.stride);
            sizes.hidden = sizes.hidden.max(values(plane, block.conv1.bias.len())?);
            sizes.residual = sizes.residual.max(values(plane, block.conv2.bias.len())?);
            if let Some(shortcut) = &block.shortcut {
                sizes.skip = sizes.skip.max(values(plane, shortcut.bias.len())?);
            }
            for conv in [Some(&block.conv1), Some(&block.conv2), block.shortcut.as_ref()].into_iter().flatten() {
                sizes.buffer = sizes.buffer.max(conv.buffer_len());
            }
        }
        Some(sizes)
    }

    /// [`Self::buffer_sizes`], refused past [`MAX_SCRATCH_BYTES`].
    fn budget(&self, cols: usize) -> Result<BufferSizes, String> {
        self.buffer_sizes(cols)
            .filter(|sizes| sizes.bytes().is_some_and(|bytes| bytes <= MAX_SCRATCH_BYTES))
            .ok_or_else(|| format!("voiceprint: {cols} frames need more than {} MiB", MAX_SCRATCH_BYTES >> 20))
    }
}

impl VoiceprintEmbedder {
    /// Loads `config.json` and `model.safetensors` from `dir`.
    pub fn load(dir: &Path) -> Result<Self, String> {
        Network::load(dir).map(Self::new)
    }

    fn new(mut network: Network) -> Self {
        network.stem = network.stem.tiled();
        network.blocks = network
            .blocks
            .into_iter()
            .map(|b| Block { conv1: b.conv1.tiled(), conv2: b.conv2.tiled(), shortcut: b.shortcut })
            .collect();
        Self {
            fbank: Fbank::new(),
            network,
            mels: Vec::new(),
            pooled: vec![0.0; POOL_DIM],
            scratch: Scratch::default(),
        }
    }

    /// Embeds one utterance (samples in -1..1). Clips under 0.25 s or over 60 s,
    /// silence, an unchanging hum and non-finite samples are errors, never a
    /// meaningless voiceprint.
    pub fn embed(&mut self, pcm_16k_mono: &[f32]) -> Result<Voiceprint, String> {
        check_audio(pcm_16k_mono)?;
        let sizes = self.network.budget(frame_count(pcm_16k_mono.len()))?;
        reserve(&mut self.mels, sizes.mels)?;
        self.scratch.reserve(&sizes)?;
        let cols = self.fbank.compute(pcm_16k_mono, &mut self.mels);
        check_features(&self.mels)?;
        let mut plane = Plane { rows: MELS, cols };
        let (network, s) = (&self.network, &mut self.scratch);
        network.stem.forward(&self.mels, plane, &mut s.buffer, &mut s.x)?;
        relu(&mut s.x);
        for block in &network.blocks {
            plane = block.forward(s, plane)?;
        }
        pool(&s.x, plane, &mut self.pooled);

        let mut print = [0.0; VOICEPRINT_DIM];
        gemm_f32(&self.pooled, &network.embedding, [1, VOICEPRINT_DIM, POOL_DIM], &mut print)
            .map_err(|err| format!("voiceprint: embedding: {err:?}"))?;
        for (v, bias) in print.iter_mut().zip(&network.embedding_bias) {
            *v += bias;
        }
        normalized(&print).ok_or_else(|| "voiceprint: the network gave no usable embedding".to_string())
    }
}

fn check_audio(pcm: &[f32]) -> Result<(), String> {
    if pcm.len() < VOICEPRINT_MIN_SAMPLES {
        return Err(format!("voiceprint: clip too short: {} samples, need {VOICEPRINT_MIN_SAMPLES}", pcm.len()));
    }
    if pcm.len() > VOICEPRINT_MAX_SAMPLES {
        return Err(format!("voiceprint: clip too long: {} samples, at most {VOICEPRINT_MAX_SAMPLES}", pcm.len()));
    }
    if !pcm.iter().all(|v| v.is_finite()) {
        return Err("voiceprint: clip holds non-finite samples".to_string());
    }
    // Samples after the last complete frame never reach the network.
    let heard = &pcm[..(frame_count(pcm.len()) - 1) * HOP + FRAME];
    let count = heard.len() as f64;
    let mean = heard.iter().map(|&v| v as f64).sum::<f64>() / count;
    let rms = (heard.iter().map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / count).sqrt();
    if rms < SILENCE_RMS {
        return Err(format!("voiceprint: clip is silent (rms {rms:.1e})"));
    }
    Ok(())
}

/// Refuses mean-normalized log-mels with nothing in them.
fn check_features(mels: &[f32]) -> Result<(), String> {
    let rms = (mels.iter().map(|&v| v as f64 * v as f64).sum::<f64>() / mels.len() as f64).sqrt();
    if !(rms >= FLAT_RMS) {
        return Err(format!("voiceprint: clip never changes (log-mel rms {rms:.1e})"));
    }
    Ok(())
}

/// Mean then unbiased standard deviation over time, each `[channel][row]`.
fn pool(x: &[f32], plane: Plane, out: &mut [f32]) {
    let channels = CHANNELS[3];
    let (means, deviations) = out.split_at_mut(POOL_DIM / 2);
    means.fill(0.0);
    deviations.fill(0.0);
    for (row, image) in x.chunks_exact(plane.cols * channels).enumerate() {
        for pixel in image.chunks_exact(channels) {
            for (c, v) in pixel.iter().enumerate() {
                means[c * POOL_ROWS + row] += v;
            }
        }
        for c in 0..channels {
            means[c * POOL_ROWS + row] /= plane.cols as f32;
        }
        for pixel in image.chunks_exact(channels) {
            for (c, v) in pixel.iter().enumerate() {
                let d = v - means[c * POOL_ROWS + row];
                deviations[c * POOL_ROWS + row] += d * d;
            }
        }
    }
    for v in deviations {
        *v = (*v / (plane.cols - 1) as f32 + POOL_EPS).sqrt();
    }
}

fn normalized(v: &Voiceprint) -> Option<Voiceprint> {
    let norm = v.iter().map(|&x| x as f64 * x as f64).sum::<f64>().sqrt();
    (norm.is_finite() && norm > 1e-6).then(|| v.map(|x| (x as f64 / norm) as f32))
}

// ---------------------------------------------------------------------------
// Gallery
// ---------------------------------------------------------------------------

/// Cosine similarity of two voiceprints of any scale, in -1..=1; `None` when
/// either is zero or holds a non-finite value.
pub fn voiceprint_similarity(a: &Voiceprint, b: &Voiceprint) -> Option<f32> {
    Some(dot(&normalized(a)?, &normalized(b)?).clamp(-1.0, 1.0))
}

/// Cosine similarity of two voiceprints that are already normalized.
fn dot(a: &Voiceprint, b: &Voiceprint) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Most characters in a person's name.
const MAX_NAME_CHARS: usize = 64;

/// The name as shown: trimmed, 1 to 64 characters, all of them visible.
fn checked_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    let hidden = |c: char| {
        c.is_control() || matches!(c, '\u{200b}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS || name.chars().any(hidden) {
        return Err(format!("voiceprint: a name needs 1 to {MAX_NAME_CHARS} visible characters, got {name:?}"));
    }
    Ok(name)
}

/// What makes two spellings the same person.
fn name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// How a [`VoiceprintGallery`] decides.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoiceprintConfig {
    /// Lowest score that counts as a known speaker. On clips around a second,
    /// different voices reach 0.6 now and then; one voice repeating a phrase
    /// scores 0.8 and up, but on different words often only 0.4 to 0.7. So
    /// enroll several phrases, and the one people will say again above all.
    /// In -1..=1.
    pub threshold: f32,
    /// Lead over the runner-up needed to name someone, in 0..=2. An exact tie
    /// never names anyone, even at 0.
    pub min_margin: f32,
    /// How many of a person's closest samples are averaged.
    pub top_k: usize,
    /// Samples kept per person.
    pub max_samples: usize,
}

impl Default for VoiceprintConfig {
    fn default() -> Self {
        Self { threshold: 0.6, min_margin: 0.05, top_k: 2, max_samples: 8 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceprintVerdict {
    /// The best candidate is the speaker.
    Known,
    /// Two people fit about equally well.
    Ambiguous,
    /// Nobody in the gallery fits.
    Unknown,
}

/// The best candidate for a voice, and how sure the gallery is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoiceprintMatch<'a> {
    /// Closest person, whatever the verdict.
    pub name: &'a str,
    pub verdict: VoiceprintVerdict,
    /// The larger of `sample_score` and `centroid_score`.
    pub best_score: f32,
    /// Runner-up's score; `None` with one person enrolled.
    pub second_best_score: Option<f32>,
    /// Lead over the runner-up; the whole score when there is none.
    pub margin: f32,
    /// Mean similarity to the person's `top_k` closest samples.
    pub sample_score: f32,
    /// Similarity to the mean of the person's samples.
    pub centroid_score: f32,
}

impl<'a> VoiceprintMatch<'a> {
    /// The speaker's name, or `None` when the caller has to ask.
    pub fn known(&self) -> Option<&'a str> {
        (self.verdict == VoiceprintVerdict::Known).then_some(self.name)
    }
}

struct Person {
    /// As first enrolled.
    name: String,
    /// [`name_key`] of `name`.
    key: String,
    /// Oldest first.
    samples: Vec<Voiceprint>,
    centroid: Voiceprint,
}

/// People and a few voice samples of each.
#[derive(Default)]
pub struct VoiceprintGallery {
    config: VoiceprintConfig,
    /// Sorted by key, so equal scores always resolve the same way.
    people: Vec<Person>,
}

impl VoiceprintGallery {
    /// An error when `threshold` or `min_margin` is out of range or not finite.
    pub fn new(config: VoiceprintConfig) -> Result<Self, String> {
        if !(-1.0..=1.0).contains(&config.threshold) {
            return Err(format!("voiceprint: threshold {} is not in -1..=1", config.threshold));
        }
        if !(0.0..=2.0).contains(&config.min_margin) {
            return Err(format!("voiceprint: min_margin {} is not in 0..=2", config.min_margin));
        }
        Ok(Self { config, people: Vec::new() })
    }

    /// Adds a sample of `name`'s voice, creating the person on the first one.
    /// Case and surrounding space do not tell people apart; the first spelling
    /// stays. Past `max_samples`, the older of the two most alike samples goes, which
    /// keeps different words, moods and rooms.
    pub fn enroll(&mut self, name: &str, print: &Voiceprint) -> Result<(), String> {
        let name = checked_name(name)?;
        let print = normalized(print).ok_or_else(|| "voiceprint: cannot enroll an empty or non-finite voiceprint".to_string())?;
        let key = name_key(name);
        let index = match self.find(&key) {
            Ok(index) => index,
            Err(index) => {
                self.people.insert(index, Person { name: name.to_string(), key, samples: Vec::new(), centroid: print });
                index
            }
        };
        let person = &mut self.people[index];
        person.samples.push(print);
        while person.samples.len() > self.config.max_samples.max(1) {
            person.samples.remove(most_redundant(&person.samples));
        }
        let mut sum = [0.0; VOICEPRINT_DIM];
        for sample in &person.samples {
            for (s, v) in sum.iter_mut().zip(sample) {
                *s += v;
            }
        }
        // Opposite samples can cancel out; the newest one then stands in.
        person.centroid = normalized(&sum).unwrap_or(print);
        Ok(())
    }

    /// Forgets a person; false when there was no such person.
    pub fn remove(&mut self, name: &str) -> bool {
        self.find(&name_key(name)).map(|index| self.people.remove(index)).is_ok()
    }

    /// Everyone enrolled with their samples, by name; enrolling these again
    /// restores the gallery.
    pub fn people(&self) -> impl Iterator<Item = (&str, &[Voiceprint])> {
        self.people.iter().map(|p| (p.name.as_str(), p.samples.as_slice()))
    }

    /// The closest person, or `None` for an empty gallery or unusable voiceprint.
    pub fn identify(&self, print: &Voiceprint) -> Option<VoiceprintMatch<'_>> {
        let print = normalized(print)?;
        let mut best: Option<VoiceprintMatch> = None;
        let mut second_best_score: Option<f32> = None;
        for person in &self.people {
            let sample_score = top_mean(&person.samples, &print, self.config.top_k);
            let centroid_score = dot(&person.centroid, &print);
            let score = sample_score.max(centroid_score);
            let beaten = match &best {
                Some(best) if score <= best.best_score => Some(score),
                previous => {
                    let beaten = previous.map(|b| b.best_score);
                    best = Some(VoiceprintMatch {
                        name: &person.name,
                        verdict: VoiceprintVerdict::Unknown,
                        best_score: score,
                        second_best_score: None,
                        margin: score,
                        sample_score,
                        centroid_score,
                    });
                    beaten
                }
            };
            second_best_score = match (second_best_score, beaten) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
        }
        let mut found = best?;
        found.second_best_score = second_best_score;
        found.margin = found.best_score - second_best_score.unwrap_or(0.0);
        // Written so that a NaN anywhere never names anyone.
        let VoiceprintConfig { threshold, min_margin, .. } = self.config;
        let fits = threshold.is_finite() && found.best_score >= threshold;
        let leads = min_margin.is_finite() && found.margin >= min_margin && found.margin > 0.0;
        found.verdict = if !fits {
            VoiceprintVerdict::Unknown
        } else if second_best_score.is_some() && !leads {
            VoiceprintVerdict::Ambiguous
        } else {
            VoiceprintVerdict::Known
        };
        Some(found)
    }

    fn find(&self, key: &str) -> Result<usize, usize> {
        self.people.binary_search_by(|p| p.key.as_str().cmp(key))
    }
}

/// The older sample of the closest pair.
fn most_redundant(samples: &[Voiceprint]) -> usize {
    let mut closest = (f32::NEG_INFINITY, 0);
    for (i, a) in samples.iter().enumerate() {
        for b in &samples[i + 1..] {
            let score = dot(a, b);
            if score > closest.0 {
                closest = (score, i);
            }
        }
    }
    closest.1
}

/// Mean similarity of `print` to its `k` closest samples.
fn top_mean(samples: &[Voiceprint], print: &Voiceprint, k: usize) -> f32 {
    let k = k.clamp(1, samples.len());
    let (mut sum, mut below) = (0.0, (f32::INFINITY, 0));
    // Selection by (score, index), so nothing is allocated and ties count once.
    for _ in 0..k {
        let mut next = (f32::NEG_INFINITY, 0);
        for (i, sample) in samples.iter().enumerate() {
            let at = (dot(sample, print), i);
            if at < below && at > next {
                next = at;
            }
        }
        sum += next.0;
        below = next;
    }
    sum / k as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_alloc;

    /// The real checkpoint, where it is installed.
    fn real_model() -> Option<std::path::PathBuf> {
        let home = match std::env::var_os("MAKEPAD_HOME").filter(|h| !h.is_empty()) {
            Some(home) => home.into(),
            None => std::env::home_dir()?.join(".makepad"),
        };
        let dir = home.join("weights/speech/wespeaker-resnet34-lm");
        if !dir.is_dir() {
            eprintln!("skipped: no WeSpeaker weights installed");
            return None;
        }
        Some(dir)
    }

    struct Noise(u64);

    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 40) as f32 / (1u64 << 23) as f32 - 1.0
        }

        fn vec(&mut self, len: usize, scale: f32) -> Vec<f32> {
            (0..len).map(|_| self.next() * scale).collect()
        }

        fn conv(&mut self, [inputs, outputs, kernel, stride]: [usize; 4]) -> Conv {
            let len = outputs * kernel * kernel * inputs;
            let scale = (3.0 / (kernel * kernel * inputs) as f32).sqrt();
            Conv { filters: Filters::Direct, weight: self.vec(len, scale), bias: self.vec(outputs, 0.1), inputs, kernel, stride }
        }
    }

    /// A buzz through moving formants: speech-like, not a real voice.
    fn vowel_clip(samples: usize, pitch: f32) -> Vec<f32> {
        let mut noise = Noise(7);
        (0..samples)
            .map(|i| {
                let t = i as f32 / VOICEPRINT_SAMPLE_RATE as f32;
                let sweep = 500.0 + 300.0 * (t * 9.0).sin();
                let voiced: f32 = (1..30)
                    .map(|h| {
                        let hz = pitch * h as f32;
                        let gain = [sweep, 1500.0, 2600.0].map(|f| 1.0 / (1.0 + ((hz - f) / 120.0).powi(2)));
                        gain.iter().sum::<f32>() * (std::f32::consts::TAU * hz * t).sin()
                    })
                    .sum();
                0.1 * voiced + 0.002 * noise.next()
            })
            .collect()
    }

    fn cosine(a: &[f64], b: &[f32]) -> f64 {
        let dot: f64 = a.iter().zip(b).map(|(&x, &y)| x * y as f64).sum();
        let (aa, bb): (f64, f64) = (a.iter().map(|x| x * x).sum(), b.iter().map(|&y| (y as f64).powi(2)).sum());
        dot / (aa * bb).sqrt()
    }

    // The reference: f64, `[channel][freq][time]`, one textbook loop per
    // operation, sharing nothing with the engine but the weights.

    fn reference_fbank(pcm: &[f32]) -> (Vec<f64>, usize) {
        use std::f64::consts::PI;
        let mel = |hz: f64| 1127.0 * (1.0 + hz / 700.0).ln();
        let frames = 1 + (pcm.len() - 400) / 160;
        let edge = |i: usize| mel(20.0) + (mel(8000.0) - mel(20.0)) * i as f64 / 81.0;
        let mut out = vec![0.0; 80 * frames];
        for t in 0..frames {
            let raw: Vec<f64> = pcm[t * 160..t * 160 + 400].iter().map(|&v| v as f64 * 32768.0).collect();
            let mean = raw.iter().sum::<f64>() / 400.0;
            let frame: Vec<f64> = (0..400)
                .map(|i| {
                    let emphasized = (raw[i] - mean) - 0.97 * (raw[i.max(1) - 1] - mean);
                    emphasized * (0.54 - 0.46 * (2.0 * PI * i as f64 / 399.0).cos())
                })
                .collect();
            let power: Vec<f64> = (0..256)
                .map(|k| {
                    let (mut re, mut im) = (0.0, 0.0);
                    for (i, v) in frame.iter().enumerate() {
                        let angle = 2.0 * PI * (k * i % 512) as f64 / 512.0;
                        re += v * angle.cos();
                        im -= v * angle.sin();
                    }
                    re * re + im * im
                })
                .collect();
            for m in 0..80 {
                let energy: f64 = (0..256)
                    .map(|k| {
                        let at = mel(k as f64 * 31.25);
                        let rise = (at - edge(m)) / (edge(m + 1) - edge(m));
                        let fall = (edge(m + 2) - at) / (edge(m + 2) - edge(m + 1));
                        power[k] * rise.min(fall).max(0.0)
                    })
                    .sum();
                out[m * frames + t] = energy.max(f32::EPSILON as f64).ln();
            }
        }
        for row in out.chunks_mut(frames) {
            let mean = row.iter().sum::<f64>() / frames as f64;
            row.iter_mut().for_each(|v| *v -= mean);
        }
        (out, frames)
    }

    fn reference_conv(conv: &Conv, x: &[f64], [rows, cols]: [usize; 2]) -> (Vec<f64>, [usize; 2]) {
        let (k, s, pad) = (conv.kernel, conv.stride, conv.kernel / 2);
        let to = [(rows + 2 * pad - k) / s + 1, (cols + 2 * pad - k) / s + 1];
        let mut out = Vec::new();
        for o in 0..conv.bias.len() {
            for r in 0..to[0] {
                for c in 0..to[1] {
                    let mut sum = conv.bias[o] as f64;
                    for kr in 0..k {
                        for kc in 0..k {
                            let (y, z) = (r * s + kr, c * s + kc);
                            if y < pad || z < pad || y - pad >= rows || z - pad >= cols {
                                continue;
                            }
                            for i in 0..conv.inputs {
                                sum += x[(i * rows + y - pad) * cols + z - pad]
                                    * conv.weight[((o * k + kr) * k + kc) * conv.inputs + i] as f64;
                            }
                        }
                    }
                    out.push(sum);
                }
            }
        }
        (out, to)
    }

    fn reference_embed(model: &Network, pcm: &[f32]) -> Vec<f64> {
        let relu = |x: &mut Vec<f64>| x.iter_mut().for_each(|v| *v = v.max(0.0));
        let (mels, frames) = reference_fbank(pcm);
        let (mut x, mut size) = reference_conv(&model.stem, &mels, [80, frames]);
        relu(&mut x);
        for block in &model.blocks {
            let (mut h, to) = reference_conv(&block.conv1, &x, size);
            relu(&mut h);
            let (h, _) = reference_conv(&block.conv2, &h, to);
            if let Some(shortcut) = &block.shortcut {
                x = reference_conv(shortcut, &x, size).0;
            }
            x.iter_mut().zip(&h).for_each(|(x, h)| *x += h);
            relu(&mut x);
            size = to;
        }
        let series: Vec<&[f64]> = x.chunks(size[1]).collect();
        let mean = |s: &[f64]| s.iter().sum::<f64>() / s.len() as f64;
        let std = |s: &[f64]| {
            let m = mean(s);
            (s.iter().map(|v| (v - m).powi(2)).sum::<f64>() / (s.len() - 1) as f64 + 1e-7).sqrt()
        };
        let stats: Vec<f64> = series.iter().map(|s| mean(s)).chain(series.iter().map(|s| std(s))).collect();
        assert_eq!(stats.len(), POOL_DIM);
        let rows = model.embedding.chunks(POOL_DIM).zip(&model.embedding_bias);
        rows.map(|(row, &bias)| row.iter().zip(&stats).map(|(&w, s)| w as f64 * s).sum::<f64>() + bias as f64).collect()
    }

    #[test]
    fn fbank_matches_the_reference() {
        let pcm = vowel_clip(4000, 140.0);
        let (expected, frames) = reference_fbank(&pcm);
        let mut mels = Vec::new();
        assert_eq!(Fbank::new().compute(&pcm, &mut mels), frames);
        for (got, want) in mels.iter().zip(&expected) {
            assert!((*got as f64 - want).abs() < 2e-3, "{got} vs {want}");
        }
    }

    #[test]
    fn convolution_matches_the_reference() {
        let mut noise = Noise(3);
        for (rows, cols) in [(6, 23), (5, 14), (2, 1), (40, 37)] {
            for shape in [[1, 5, 3, 1], [4, 7, 3, 1], [4, 7, 3, 2], [4, 7, 1, 2]] {
                let conv = noise.conv(shape);
                let channels = conv.inputs;
                let x = noise.vec(rows * cols * channels, 1.0);
                let planar: Vec<f64> = (0..channels)
                    .flat_map(|c| x.iter().skip(c).step_by(channels).map(|&v| v as f64))
                    .collect();
                let (expected, size) = reference_conv(&conv, &planar, [rows, cols]);
                let check = |conv: &Conv| {
                    let mut out = Vec::new();
                    let to = conv.forward(&x, Plane { rows, cols }, &mut Vec::new(), &mut out).unwrap();
                    assert_eq!([to.rows, to.cols], size);
                    let pixels = to.rows * to.cols;
                    for (i, got) in out.iter().enumerate() {
                        let want = expected[i % shape[1] * pixels + i / shape[1]];
                        assert!((*got as f64 - want).abs() < 1e-5, "{shape:?}: {got} vs {want}");
                    }
                };
                check(&conv);
                let tiled = conv.tiled();
                assert_eq!(tiled.filters == Filters::Tiled, shape[2] == 3 && shape[3] == 1);
                check(&tiled);
            }
        }
    }

    /// Random weights, with one block per stage to reach every buffer at its real size.
    fn small_network() -> Network {
        let mut noise = Noise(11);
        let mut blocks = Vec::new();
        let mut inputs = CHANNELS[0];
        for (stage, outputs) in CHANNELS.into_iter().enumerate() {
            let stride = if stage == 0 { 1 } else { 2 };
            blocks.push(Block {
                conv1: noise.conv([inputs, outputs, 3, stride]),
                conv2: noise.conv([outputs, outputs, 3, 1]),
                shortcut: (stage > 0).then(|| noise.conv([inputs, outputs, 1, stride])),
            });
            inputs = outputs;
        }
        let stem = noise.conv([1, CHANNELS[0], 3, 1]);
        let embedding = noise.vec(VOICEPRINT_DIM * POOL_DIM, 0.02);
        let embedding_bias = vec![0.0; VOICEPRINT_DIM];
        Network { stem, blocks, embedding, embedding_bias }
    }

    #[test]
    fn warm_embed_allocates_nothing() {
        let long = vowel_clip(8000, 120.0);
        for next in [&long[..], &long[..5000]] {
            let mut model = VoiceprintEmbedder::new(small_network());
            let first = model.embed(&long).unwrap();
            let mut print = first;
            assert_eq!(test_alloc::measured(|| print = model.embed(next).unwrap()), 0);
            assert_eq!(test_alloc::measured(|| print = model.embed(&long).unwrap()), 0);
            assert_eq!(first, print);
        }
    }

    #[test]
    fn long_clips_are_refused_before_any_memory_is_taken() {
        let mut model = VoiceprintEmbedder::new(small_network());
        let err = model.embed(&vec![0.1; VOICEPRINT_MAX_SAMPLES + 1]).unwrap_err();
        assert!(err.contains("too long"), "{err}");
        assert_eq!(model.mels.capacity() + model.scratch.x.capacity(), 0);

        // The longest clip fits the budget; more frames or an overflow do not.
        let longest = frame_count(VOICEPRINT_MAX_SAMPLES);
        assert!(model.network.budget(longest).is_ok());
        for cols in [longest * 2, usize::MAX / 1000, usize::MAX] {
            assert!(model.network.budget(cols).unwrap_err().contains("256 MiB"));
        }
        assert!(reserve(&mut Vec::new(), usize::MAX).unwrap_err().contains("no memory"));
    }

    #[test]
    fn buffers_are_planned_exactly() {
        let mut model = VoiceprintEmbedder::new(small_network());
        let pcm = vowel_clip(5333, 120.0);
        model.embed(&pcm).unwrap();
        let sizes = model.network.budget(frame_count(pcm.len())).unwrap();
        let s = &model.scratch;
        // The three shortcuts leave the image and its spare swapped.
        let held = [&model.mels, &s.skip, &s.hidden, &s.residual, &s.x, &s.buffer].map(|v| v.capacity());
        assert_eq!(held, [sizes.mels, sizes.x, sizes.hidden, sizes.residual, sizes.skip, sizes.buffer]);
    }

    #[test]
    fn unusable_audio_is_refused() {
        let voice = vowel_clip(VOICEPRINT_MIN_SAMPLES, 120.0);
        assert!(check_audio(&voice).is_ok());
        let mut broken = voice.clone();
        broken[99] = f32::NAN;
        // The last 80 of 4000 samples complete no frame.
        let mut late = [0.0; 4000];
        late[3999] = 1.0;
        let mut late_nan = voice.clone();
        late_nan[3999] = f32::INFINITY;
        for (pcm, reason) in [
            (&voice[..0], "too short"),
            (&voice[1..], "too short"),
            (&[0.0; 8000][..], "silent"),
            (&[0.3; 8000][..], "silent"),
            (&late[..], "silent"),
            (&broken[..], "non-finite"),
            (&late_nan[..], "non-finite"),
        ] {
            let err = check_audio(pcm).unwrap_err();
            assert!(err.contains(reason), "{err}");
        }
        // A 100 Hz hum repeats every hop: loud, but the same in every frame.
        let hum: Vec<f32> =
            (0..8000).map(|i| 0.3 * (std::f32::consts::TAU * (i % 160) as f32 / 160.0).sin()).collect();
        let err = VoiceprintEmbedder::new(small_network()).embed(&hum).unwrap_err();
        assert!(err.contains("never changes"), "{err}");
    }

    const GOOD_CONFIG: &str = r#"{"model_type": "wespeaker-resnet34-lm", "sample_rate": 16000, "n_mels": 80,
        "embedding_dim": 256, "layers": [3, 4, 6, 3], "channels": [32, 64, 128, 256], "pooling_output_dim": 5120}"#;

    #[test]
    fn config_is_checked() {
        let good = GOOD_CONFIG;
        check_config(good).unwrap();
        for (from, to, reason) in [
            ("16000", "8000", "sample_rate"),
            ("[3, 4, 6, 3]", "[3, 4, 23, 3]", "layers"),
            ("resnet34", "resnet293", "model_type"),
            ("}", "", "config.json"),
        ] {
            let err = check_config(&good.replace(from, to)).unwrap_err();
            assert!(err.contains(reason), "{err}");
        }
        for trailing in ["{}", " {\"model_type\": \"other\"}", "x"] {
            assert!(check_config(&format!("{good}{trailing}")).unwrap_err().contains("config.json"));
        }
        assert!(VoiceprintEmbedder::load(Path::new("no/such/model")).is_err());
    }

    /// Header of a checkpoint with these F32 tensors, and its payload size.
    fn checkpoint_header(tensors: &[(String, Vec<usize>)]) -> (Vec<u8>, u64) {
        let mut at = 0;
        let entries: Vec<String> = tensors
            .iter()
            .map(|(name, shape)| {
                let start = at;
                at += 4 * shape.iter().product::<usize>();
                format!(r#""{name}":{{"dtype":"F32","shape":{shape:?},"data_offsets":[{start},{at}]}}"#)
            })
            .collect();
        let json = format!("{{{}}}", entries.join(","));
        ([&(json.len() as u64).to_le_bytes()[..], json.as_bytes()].concat(), at as u64)
    }

    #[test]
    fn checkpoint_holds_exactly_the_network() {
        let mut tensors = Vec::new();
        let mut conv = |name: String, [inputs, outputs, kernel]: [usize; 3]| {
            tensors.push((format!("{name}.weight"), vec![outputs, kernel, kernel, inputs]));
            tensors.push((format!("{name}.bias"), vec![outputs]));
        };
        conv("conv1".into(), [1, 32, 3]);
        let mut inputs = 32;
        for (layer, (blocks, outputs)) in [(3, 32), (4, 64), (6, 128), (3, 256)].into_iter().enumerate() {
            for block in 0..blocks {
                let name = format!("layer{}.{block}", layer + 1);
                conv(format!("{name}.conv1"), [inputs, outputs, 3]);
                conv(format!("{name}.conv2"), [outputs, outputs, 3]);
                if inputs != outputs {
                    conv(format!("{name}.shortcut"), [inputs, outputs, 1]);
                }
                inputs = outputs;
            }
        }
        tensors.push(("embedding.weight".into(), vec![256, 5120]));
        tensors.push(("embedding.bias".into(), vec![256]));
        assert_eq!(tensors.len(), 74);

        let dir = std::env::temp_dir().join(format!("makepad-voiceprint-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), GOOD_CONFIG).unwrap();
        let load = |tensors: &[(String, Vec<usize>)]| {
            use std::io::Write;
            let (header, payload) = checkpoint_header(tensors);
            let mut file = std::fs::File::create(dir.join("model.safetensors")).unwrap();
            file.write_all(&header).unwrap();
            // All-zero weights, as a hole in the file.
            file.set_len(header.len() as u64 + payload).unwrap();
            Network::load(&dir).map(|_| ())
        };
        let exact = load(&tensors);
        tensors.push(("layer5.0.conv1.bias".into(), vec![4]));
        let extra = load(&tensors);
        std::fs::remove_dir_all(&dir).unwrap();
        exact.unwrap();
        let err = extra.unwrap_err();
        assert!(err.contains("holds 75 tensors, expected 74"), "{err}");
    }

    #[test]
    fn real_weights_match_the_reference() {
        let Some(dir) = real_model() else { return };
        let stored = Network::load(&dir).unwrap();
        let mut model = VoiceprintEmbedder::load(&dir).unwrap();
        for (samples, pitch) in [(VOICEPRINT_MIN_SAMPLES, 210.0), (5333, 110.0)] {
            let pcm = vowel_clip(samples, pitch);
            let expected = reference_embed(&stored, &pcm);
            let similarity = cosine(&expected, &model.embed(&pcm).unwrap());
            assert!(similarity > 0.99999, "{similarity}");
        }
    }

    /// A voiceprint at `cos` to axis 0, the rest along `axis`.
    fn print_at(cos: f32, axis: usize) -> Voiceprint {
        let mut v = [0.0; VOICEPRINT_DIM];
        v[0] = cos;
        v[axis] = (1.0 - cos * cos).sqrt();
        v
    }

    #[test]
    fn gallery_names_known_voices_only() {
        let heard = print_at(1.0, 1);
        let mut gallery = VoiceprintGallery::default();
        assert_eq!(gallery.identify(&heard), None);
        gallery.enroll("Bo", &print_at(0.3, 1)).unwrap();
        let found = gallery.identify(&heard).unwrap();
        assert_eq!((found.known(), found.verdict, found.second_best_score), (None, VoiceprintVerdict::Unknown, None));

        gallery.enroll("Ada", &print_at(0.8, 2)).unwrap();
        gallery.enroll("Ada", &print_at(0.7, 3)).unwrap();
        let found = gallery.identify(&heard).unwrap();
        assert_eq!(found.known(), Some("Ada"));
        assert!((found.sample_score - 0.75).abs() < 1e-5 && found.centroid_score > found.sample_score);
        assert_eq!(found.best_score, found.centroid_score);
        assert!((found.second_best_score.unwrap() - 0.3).abs() < 1e-5);
        assert!((found.margin - (found.best_score - 0.3)).abs() < 1e-5);

        assert!(gallery.remove("Ada") && !gallery.remove("Ada"));
        assert_eq!(gallery.identify(&heard).unwrap().name, "Bo");
        assert!(gallery.enroll("Ada", &[0.0; VOICEPRINT_DIM]).is_err());
        assert!(gallery.identify(&[f32::NAN; VOICEPRINT_DIM]).is_none());
    }

    #[test]
    fn gallery_ties_are_ambiguous_in_any_order() {
        for names in [["Ada", "Bo", "Cy"], ["Cy", "Bo", "Ada"]] {
            let mut gallery = VoiceprintGallery::default();
            for name in names {
                gallery.enroll(name, &print_at(0.8, 1)).unwrap();
            }
            let found = gallery.identify(&print_at(1.0, 1)).unwrap();
            assert_eq!((found.name, found.verdict, found.margin), ("Ada", VoiceprintVerdict::Ambiguous, 0.0));
        }
    }

    #[test]
    fn similarity_takes_any_voiceprint() {
        let a = print_at(0.6, 1);
        let same = |x: Option<f32>, y: f32| assert!((x.unwrap() - y).abs() < 1e-6 && x.unwrap().abs() <= 1.0);
        same(voiceprint_similarity(&a, &a), 1.0);
        same(voiceprint_similarity(&a, &a.map(|v| -v)), -1.0);
        same(voiceprint_similarity(&a.map(|v| v * 1e30), &print_at(1.0, 1).map(|v| v * 0.01)), 0.6);
        // Rounding must not push a voice past 1 against itself.
        let mut noise = Noise(5);
        for _ in 0..100 {
            let v: Voiceprint = std::array::from_fn(|_| noise.next());
            same(voiceprint_similarity(&v, &v), 1.0);
        }
        let mut broken = a;
        broken[200] = f32::INFINITY;
        for bad in [[0.0; VOICEPRINT_DIM], [f32::NAN; VOICEPRINT_DIM], broken] {
            assert_eq!((voiceprint_similarity(&a, &bad), voiceprint_similarity(&bad, &a)), (None, None));
        }
    }

    #[test]
    fn bad_limits_never_name_anyone() {
        let gallery = |threshold: f32, min_margin: f32, people: &[(&str, f32)]| {
            let config = VoiceprintConfig { threshold, min_margin, ..Default::default() };
            // Past the check in `new`, to see `identify` hold on its own.
            let mut gallery = VoiceprintGallery { config, people: Vec::new() };
            for &(name, cos) in people {
                gallery.enroll(name, &print_at(cos, 1)).unwrap();
            }
            (VoiceprintGallery::new(config).is_ok(), gallery.identify(&print_at(1.0, 1)).unwrap().verdict)
        };
        let two = [("Ada", 0.9), ("Bo", 0.2)];
        for threshold in [f32::NAN, f32::NEG_INFINITY, f32::INFINITY] {
            assert_eq!(gallery(threshold, 0.05, &two[..1]), (false, VoiceprintVerdict::Unknown));
        }
        for min_margin in [f32::NAN, f32::NEG_INFINITY, f32::INFINITY] {
            assert_eq!(gallery(0.6, min_margin, &two), (false, VoiceprintVerdict::Ambiguous));
        }
        for (threshold, min_margin) in [(1.1, 0.05), (-1.1, 0.05), (0.6, -0.1), (0.6, 2.1)] {
            assert!(!gallery(threshold, min_margin, &two).0);
        }
        // A tie stays a tie with no or a negative margin asked for.
        let tie = [("Ada", 0.9), ("Bo", 0.9)];
        assert_eq!(gallery(0.6, 0.0, &tie), (true, VoiceprintVerdict::Ambiguous));
        assert_eq!(gallery(0.6, -1.0, &tie), (false, VoiceprintVerdict::Ambiguous));
        assert_eq!(gallery(0.6, 0.0, &two), (true, VoiceprintVerdict::Known));
        assert_eq!((gallery(-1.0, 0.0, &two).0, gallery(1.0, 2.0, &two).0), (true, true));
    }

    #[test]
    fn spellings_of_a_name_are_one_person() {
        let mut gallery = VoiceprintGallery::default();
        for name in ["Zoë", "Ada", " ada ", "bo", "ZOË"] {
            gallery.enroll(name, &print_at(0.8, 1)).unwrap();
        }
        let people: Vec<_> = gallery.people().map(|(name, samples)| (name, samples.len())).collect();
        assert_eq!(people, [("Ada", 2), ("bo", 1), ("Zoë", 2)]);
        assert!(gallery.remove("BO") && gallery.remove("zoë ") && !gallery.remove("bo"));
        assert_eq!(gallery.identify(&print_at(1.0, 1)).unwrap().known(), Some("Ada"));

        let longest = "é".repeat(MAX_NAME_CHARS);
        gallery.enroll(&longest, &print_at(0.1, 2)).unwrap();
        for name in ["", "  ", "a\nb", "a\0", "a\u{202e}b", "\u{200b}", &format!("{longest}x")] {
            assert!(gallery.enroll(name, &print_at(0.8, 1)).unwrap_err().contains("visible"), "{name:?}");
        }
        assert_eq!(gallery.people().count(), 2);
        assert!(gallery.remove("ada") && gallery.people().count() == 1);
    }

    #[test]
    fn gallery_keeps_the_most_varied_samples() {
        let mut gallery = VoiceprintGallery::new(VoiceprintConfig { max_samples: 3, ..Default::default() }).unwrap();
        for (cos, axis) in [(0.5, 1), (0.9, 2), (0.6, 3), (0.91, 2)] {
            gallery.enroll("Ada", &print_at(cos, axis)).unwrap();
        }
        let (name, samples) = gallery.people().next().unwrap();
        let kept: Vec<f32> = samples.iter().map(|s| (s[0] * 100.0).round() / 100.0).collect();
        assert_eq!((name, kept), ("Ada", vec![0.5, 0.6, 0.91]));
    }
}
