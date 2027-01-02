//! Face identity embeddings: FaceNet's InceptionResnetV1 (VGGFace2 checkpoint
//! 20180402-114759), a face crop in, a unit vector of 512 floats out. Two crops of one person
//! have a high cosine similarity; [`crate::face_memory`] turns that into names.
//!
//! The network is small (28 M parameters, about 1.4 G multiply-adds), so it runs on the CPU
//! matrix unit and leaves the GPU to drawing. Batch norms are folded into the convolutions while
//! loading, activations are channels-last, and every convolution is one matrix product over
//! gathered windows.
//!
//! No face detector: callers bring the face box, from a detector or from the head keypoints of
//! SAM 3D Body ([`FaceBox::from_landmarks`]).

use crate::{DiffusionError, Result};
use makepad_ai_cpu_matrix::{gemm_f32, gemm_packed_f32, PackedF32};
use makepad_ai_loader::{MlxDType, MlxSafetensorsHeader};
use std::collections::HashSet;
use std::path::Path;

pub const FACENET_MODEL_ID: &str = "facenet-vggface2";
/// Side of the square crop the network reads.
pub const FACENET_INPUT: usize = 160;
pub const FACENET_EMBEDDING: usize = 512;
const ROW_LEN: usize = FACENET_INPUT * 3;
const INPUT_LEN: usize = FACENET_INPUT * ROW_LEN;
/// A unit vector.
pub type FaceEmbedding = [f32; FACENET_EMBEDDING];

/// The identities of the training classifier. Its layer is in the checkpoint, checked, not kept.
const CLASSES: usize = 8631;
const BN_EPS: f32 = 1e-3;
/// Output pixels gathered per product, so the gathered windows stay in cache.
const TILE: usize = 128;
/// The room around a face box that the training crops had, per side.
const CROP_MARGIN: f32 = 0.1;
/// A smaller face holds too little detail to tell people apart.
const MIN_FACE_PIXELS: f32 = 20.0;

fn bad(message: impl std::fmt::Display) -> DiffusionError {
    DiffusionError::model(format!("facenet: {message}"))
}

/// A face in pixel coordinates of its picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FaceBox {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl FaceBox {
    pub fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    /// The face around two eyes and a nose tip. The larger of the two scales wins, so a turned
    /// head (eyes close together) keeps its size. None when the points coincide or are not finite.
    pub fn from_landmarks(eye_a: [f32; 2], eye_b: [f32; 2], nose: [f32; 2]) -> Option<Self> {
        let mid = [(eye_a[0] + eye_b[0]) * 0.5, (eye_a[1] + eye_b[1]) * 0.5];
        let to_nose = [nose[0] - mid[0], nose[1] - mid[1]];
        let eyes = (eye_a[0] - eye_b[0]).hypot(eye_a[1] - eye_b[1]);
        // Proportions of the usual five-point face template (96 x 112, eyes 35 apart, nose 20
        // below them).
        let width = (eyes * 2.73).max(to_nose[0].hypot(to_nose[1]) * 4.8);
        let height = width * 112.0 / 96.0;
        let (x, y) = (mid[0] + to_nose[0] * 0.21, mid[1] + to_nose[1] * 0.21);
        let face = Self::new(x - width * 0.5, y - height * 0.5, x + width * 0.5, y + height * 0.5);
        (width > 0.0 && face.is_finite()).then_some(face)
    }

    /// A guess at the head of an upright, fully visible person. Good enough to try a name on,
    /// not to learn a face from.
    pub fn head_of_person(person: Self) -> Self {
        let (width, height) = (person.x1 - person.x0, person.y1 - person.y0);
        let head = (height / 7.5).min(width);
        let x = (person.x0 + person.x1) * 0.5;
        Self::new(x - head * 0.43, person.y0, x + head * 0.43, person.y0 + head)
    }

    fn is_finite(&self) -> bool {
        [self.x0, self.y0, self.x1, self.y1].iter().all(|v| v.is_finite())
    }

    /// An error unless this box, without any margin, shows enough of a face inside a picture of
    /// this size.
    pub fn check(&self, width: usize, height: usize) -> Result<()> {
        let (w, h) = (self.x1 - self.x0, self.y1 - self.y0);
        let seen_w = self.x1.min(width as f32) - self.x0.max(0.0);
        let seen_h = self.y1.min(height as f32) - self.y0.max(0.0);
        // `min` and `max` drop a NaN, so the corners are checked on their own.
        if self.is_finite() && w.is_finite() && h.is_finite() && seen_w >= MIN_FACE_PIXELS && seen_h >= MIN_FACE_PIXELS {
            return Ok(());
        }
        Err(bad(format_args!("{self:?} shows no face of at least {MIN_FACE_PIXELS} pixels in a {width}x{height} picture")))
    }

    /// With the room the training crops had around the face.
    fn with_margin(self) -> Self {
        let (w, h) = ((self.x1 - self.x0) * CROP_MARGIN, (self.y1 - self.y0) * CROP_MARGIN);
        Self::new(self.x0 - w, self.y0 - h, self.x1 + w, self.y1 + h)
    }
}

/// Cuts `face` with the training margin out of an RGB8 picture and resamples it to the network's
/// input: channels-last RGB, `(value - 127.5) / 128`. Like the training crops, the box is clipped
/// to the picture and stretched to a square.
pub fn face_crop(rgb: &[u8], width: usize, height: usize, face: FaceBox) -> Result<Vec<f32>> {
    face.check(width, height)?;
    let mut out = vec![0.0; INPUT_LEN];
    crop_into(rgb, width, height, face.with_margin(), &mut CropScratch::default(), &mut out)?;
    Ok(out)
}

/// Resampling weights and one resampled picture row, reused from crop to crop.
#[derive(Default)]
struct CropScratch {
    columns: Taps,
    rows: Taps,
    line: Vec<f32>,
}

/// `area` is a checked box, with or without its margin. One picture row at a time, so a long
/// thin picture needs no more memory than its weights.
fn crop_into(rgb: &[u8], width: usize, height: usize, area: FaceBox, scratch: &mut CropScratch, out: &mut [f32]) -> Result<()> {
    if width == 0 || width.checked_mul(height).and_then(|n| n.checked_mul(3)) != Some(rgb.len()) {
        return Err(bad(format_args!("{} bytes are not a {width}x{height} RGB picture", rgb.len())));
    }
    let CropScratch { columns, rows, line } = scratch;
    columns.fill(area.x0.max(0.0), area.x1.min(width as f32), width);
    rows.fill(area.y0.max(0.0), area.y1.min(height as f32), height);
    out.fill(-127.5 / 128.0);
    // Spans start and end in order: the output rows before `open` are complete.
    let mut open = 0;
    for y in rows.spans[0].start..rows.spans[FACENET_INPUT - 1].end() {
        line.clear();
        line.resize(ROW_LEN, 0.0);
        let pixels = &rgb[y * width * 3..(y + 1) * width * 3];
        for (span, out) in columns.spans.iter().zip(line.chunks_exact_mut(3)) {
            for (tap, pixel) in columns.of(span).iter().zip(pixels[span.start * 3..].chunks_exact(3)) {
                for c in 0..3 { out[c] += tap * f32::from(pixel[c]) }
            }
        }
        while rows.spans[open].end() <= y { open += 1 }
        for (span, out) in rows.spans.iter().zip(out.chunks_exact_mut(ROW_LEN)).skip(open) {
            if span.start > y { break }
            let tap = rows.of(span)[y - span.start];
            for (out, value) in out.iter_mut().zip(line.iter()) { *out += tap * value / 128.0 }
        }
    }
    Ok(())
}

/// The picture pixels one output pixel reads, weights at `at` of [`Taps::weights`].
#[derive(Clone, Copy)]
struct Span {
    start: usize,
    at: usize,
    len: usize,
}

impl Span {
    fn end(&self) -> usize { self.start + self.len }
}

/// Resampling weights of one axis.
#[derive(Default)]
struct Taps {
    spans: Vec<Span>,
    weights: Vec<f32>,
}

impl Taps {
    fn of(&self, span: &Span) -> &[f32] { &self.weights[span.at..span.at + span.len] }

    /// Bilinear weights from `[from, to)` of an axis of `len` pixels to the input side. The
    /// triangle widens with the scale, so shrinking a large face averages instead of skipping
    /// pixels.
    fn fill(&mut self, from: f32, to: f32, len: usize) {
        self.spans.clear();
        self.weights.clear();
        let scale = (to - from) / FACENET_INPUT as f32;
        let reach = scale.max(1.0);
        for i in 0..FACENET_INPUT {
            let centre = from + (i as f32 + 0.5) * scale;
            let start = ((centre - reach).floor().max(0.0) as usize).min(len - 1);
            let end = ((centre + reach).ceil().max(0.0) as usize).clamp(start + 1, len);
            let at = self.weights.len();
            self.weights.extend((start..end).map(|p| (1.0 - (p as f32 + 0.5 - centre).abs() / reach).max(0.0)));
            let taps = &mut self.weights[at..];
            let sum: f32 = taps.iter().sum();
            if sum > 0.0 { taps.iter_mut().for_each(|tap| *tap /= sum) } else { taps[0] = 1.0 }
            self.spans.push(Span { start, at, len: end - start });
        }
    }
}

/// Kernel, stride and padding, height first.
#[derive(Clone, Copy)]
struct Window {
    kernel: [usize; 2],
    stride: usize,
    pad: [usize; 2],
}

const fn window(kernel: [usize; 2], stride: usize, pad: [usize; 2]) -> Window {
    Window { kernel, stride, pad }
}

const POINT: Window = window([1, 1], 1, [0, 0]);
const VALID: Window = window([3, 3], 1, [0, 0]);
const SAME: Window = window([3, 3], 1, [1, 1]);
const HALF: Window = window([3, 3], 2, [0, 0]);

/// A convolution with its batch norm folded in.
struct Conv {
    window: Window,
    inputs: usize,
    outputs: usize,
    /// `[outputs, kernel height, kernel width, inputs]`
    weight: PackedF32,
    bias: Vec<f32>,
}

impl Conv {
    fn new(window: Window, inputs: usize, outputs: usize, weight: Vec<f32>, bias: Vec<f32>) -> Result<Self> {
        let weight = PackedF32::new(weight, outputs, window.kernel[0] * window.kernel[1] * inputs)
            .map_err(|error| bad(format_args!("convolution weights: {error:?}")))?;
        Ok(Self { window, inputs, outputs, weight, bias })
    }
}

/// `x + up(concat(branches(x)))`, the residual scale folded into `up`.
struct Residual {
    branches: Vec<Vec<Conv>>,
    up: Conv,
    relu: bool,
}

/// The branches and a max pool side by side, halving the picture.
struct Reduction {
    branches: Vec<Vec<Conv>>,
}

enum Layer {
    Conv(Conv),
    MaxPool,
    Residual(Residual),
    Reduction(Reduction),
}

/// Channels-last activations.
struct Map {
    height: usize,
    width: usize,
    channels: usize,
    data: Vec<f32>,
}

/// Activation buffers handed from layer to layer: a warm pass allocates none.
#[derive(Default)]
struct Scratch {
    free: Vec<Vec<f32>>,
    windows: Vec<f32>,
    packed: Vec<f32>,
    mean: Vec<f32>,
    crop: CropScratch,
}

impl Scratch {
    /// Contents are stale; every layer overwrites its whole output.
    fn map(&mut self, height: usize, width: usize, channels: usize) -> Map {
        let len = height * width * channels;
        let fit = (0..self.free.len()).filter(|&i| self.free[i].capacity() >= len)
            .min_by_key(|&i| self.free[i].capacity());
        let mut data = fit.map(|i| self.free.swap_remove(i)).unwrap_or_default();
        data.resize(len, 0.0);
        Map { height, width, channels, data }
    }

    fn give_back(&mut self, map: Map) { self.free.push(map.data) }
}

pub struct FaceNet {
    layers: Vec<Layer>,
    /// `[512, 1792]`, the last batch norm folded in.
    head: Vec<f32>,
    head_bias: Vec<f32>,
    scratch: Scratch,
}

impl FaceNet {
    /// Reads and checks the whole checkpoint: every tensor of the architecture with its exact
    /// shape and finite values, and nothing else.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let header = MlxSafetensorsHeader::load(path)?;
        let mut weights = Weights { header: &header, seen: HashSet::new() };
        let w = &mut weights;
        let mut layers = vec![
            Layer::Conv(w.conv("conv2d_1a", 3, 32, HALF)?),
            Layer::Conv(w.conv("conv2d_2a", 32, 32, VALID)?),
            Layer::Conv(w.conv("conv2d_2b", 32, 64, SAME)?),
            Layer::MaxPool,
            Layer::Conv(w.conv("conv2d_3b", 64, 80, POINT)?),
            Layer::Conv(w.conv("conv2d_4a", 80, 192, VALID)?),
            Layer::Conv(w.conv("conv2d_4b", 192, 256, HALF)?),
        ];
        for i in 0..5 {
            layers.push(w.residual(&format!("repeat_1.{i}"), 256, 0.17, true, &[
                &[(32, POINT)],
                &[(32, POINT), (32, SAME)],
                &[(32, POINT), (32, SAME), (32, SAME)],
            ])?);
        }
        layers.push(w.reduction("mixed_6a", 256, &[
            &[(384, HALF)],
            &[(192, POINT), (192, SAME), (256, HALF)],
        ])?);
        for i in 0..10 {
            layers.push(w.residual(&format!("repeat_2.{i}"), 896, 0.10, true, &[
                &[(128, POINT)],
                &[(128, POINT), (128, window([1, 7], 1, [0, 3])), (128, window([7, 1], 1, [3, 0]))],
            ])?);
        }
        layers.push(w.reduction("mixed_7a", 896, &[
            &[(256, POINT), (384, HALF)],
            &[(256, POINT), (256, HALF)],
            &[(256, POINT), (256, SAME), (256, HALF)],
        ])?);
        let last: &[&[(usize, Window)]] = &[
            &[(192, POINT)],
            &[(192, POINT), (192, window([1, 3], 1, [0, 1])), (192, window([3, 1], 1, [1, 0]))],
        ];
        for i in 0..5 {
            layers.push(w.residual(&format!("repeat_3.{i}"), 1792, 0.20, true, last)?);
        }
        layers.push(w.residual("block8", 1792, 1.0, false, last)?);

        let mut head = w.tensor("last_linear.weight", &[FACENET_EMBEDDING, 1792])?;
        let head_bias = w.fold_norm("last_bn", &mut head, FACENET_EMBEDDING)?;
        w.tensor("logits.weight", &[CLASSES, FACENET_EMBEDDING])?;
        w.tensor("logits.bias", &[CLASSES])?;
        if let Some(name) = header.tensors.keys().find(|name| !weights.seen.contains(*name)) {
            return Err(bad(format_args!("unexpected tensor {name}")));
        }
        Ok(Self { layers, head, head_bias, scratch: Scratch::default() })
    }

    /// The identity of the face in `face` of an RGB8 picture.
    pub fn embed_face(&mut self, rgb: &[u8], width: usize, height: usize, face: FaceBox) -> Result<FaceEmbedding> {
        face.check(width, height)?;
        self.embed_area(rgb, width, height, face.with_margin())
    }

    /// The identity of a picture that is itself a face crop.
    pub fn embed_crop(&mut self, rgb: &[u8], width: usize, height: usize) -> Result<FaceEmbedding> {
        let whole = FaceBox::new(0.0, 0.0, width as f32, height as f32);
        whole.check(width, height)?;
        self.embed_area(rgb, width, height, whole)
    }

    fn embed_area(&mut self, rgb: &[u8], width: usize, height: usize, area: FaceBox) -> Result<FaceEmbedding> {
        let mut x = self.scratch.map(FACENET_INPUT, FACENET_INPUT, 3);
        crop_into(rgb, width, height, area, &mut self.scratch.crop, &mut x.data)?;
        self.run(x)
    }

    /// The identity of a normalized crop, as [`face_crop`] makes it.
    pub fn embed(&mut self, input: &[f32]) -> Result<FaceEmbedding> {
        if input.len() != INPUT_LEN || !input.iter().all(|v| v.is_finite()) {
            return Err(bad("the input is not a finite 160x160 RGB crop"));
        }
        let mut x = self.scratch.map(FACENET_INPUT, FACENET_INPUT, 3);
        x.data.copy_from_slice(input);
        self.run(x)
    }

    fn run(&mut self, mut x: Map) -> Result<FaceEmbedding> {
        let scratch = &mut self.scratch;
        for layer in &self.layers {
            x = match layer {
                Layer::Residual(block) => block.forward(x, scratch)?,
                Layer::Conv(conv) => step(x, scratch, |x, s| conv.forward(x, s, true))?,
                Layer::MaxPool => step(x, scratch, |x, s| Ok(max_pool(x, s)))?,
                Layer::Reduction(block) => step(x, scratch, |x, s| {
                    let pooled = max_pool(x, s);
                    branches(&block.branches, x, Some(pooled), s)
                })?,
            };
        }
        let mut mean = std::mem::take(&mut scratch.mean);
        mean.clear();
        mean.resize(x.channels, 0.0);
        for pixel in x.data.chunks_exact(x.channels) {
            for (sum, value) in mean.iter_mut().zip(pixel) { *sum += value }
        }
        let pixels = (x.height * x.width) as f32;
        mean.iter_mut().for_each(|sum| *sum /= pixels);
        scratch.give_back(x);
        let mut out = [0.0f32; FACENET_EMBEDDING];
        gemm_f32(&mean, &self.head, [1, FACENET_EMBEDDING, mean.len()], &mut out)
            .map_err(|error| bad(format_args!("head: {error:?}")))?;
        scratch.mean = mean;
        for (value, bias) in out.iter_mut().zip(&self.head_bias) { *value += bias }
        unit(&out).ok_or_else(|| bad("the network gave no usable embedding"))
    }
}

/// `values` at length 1, or None when they have no direction (zero or not finite).
pub fn unit(values: &FaceEmbedding) -> Option<FaceEmbedding> {
    let norm = values.iter().map(|v| f64::from(*v) * f64::from(*v)).sum::<f64>().sqrt();
    (norm.is_finite() && norm > 1e-6).then(|| values.map(|v| (f64::from(v) / norm) as f32))
}

/// Cosine similarity of two unit vectors.
pub fn similarity(a: &FaceEmbedding, b: &FaceEmbedding) -> f32 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

fn step(x: Map, scratch: &mut Scratch, run: impl FnOnce(&Map, &mut Scratch) -> Result<Map>) -> Result<Map> {
    let out = run(&x, scratch)?;
    scratch.give_back(x);
    Ok(out)
}

/// Runs every branch on `x` and joins their channels in order, `tail` last.
fn branches(all: &[Vec<Conv>], x: &Map, tail: Option<Map>, scratch: &mut Scratch) -> Result<Map> {
    let channels = all.iter().map(|chain| chain[chain.len() - 1].outputs).sum::<usize>()
        + tail.as_ref().map_or(0, |tail| tail.channels);
    let mut out: Option<Map> = None;
    let mut at = 0;
    let mut join = |part: Map, scratch: &mut Scratch| {
        let out = out.get_or_insert_with(|| scratch.map(part.height, part.width, channels));
        for (out, pixel) in out.data.chunks_exact_mut(channels).zip(part.data.chunks_exact(part.channels)) {
            out[at..at + part.channels].copy_from_slice(pixel);
        }
        at += part.channels;
        scratch.give_back(part);
    };
    for chain in all {
        let mut part = chain[0].forward(x, scratch, true)?;
        for conv in &chain[1..] { part = step(part, scratch, |x, s| conv.forward(x, s, true))? }
        join(part, scratch);
    }
    if let Some(tail) = tail { join(tail, scratch) }
    out.ok_or_else(|| bad("a block without branches"))
}

impl Residual {
    fn forward(&self, mut x: Map, scratch: &mut Scratch) -> Result<Map> {
        let joined = branches(&self.branches, &x, None, scratch)?;
        let up = step(joined, scratch, |x, s| self.up.forward(x, s, false))?;
        for (x, up) in x.data.iter_mut().zip(&up.data) {
            let sum = *x + up;
            *x = if self.relu { sum.max(0.0) } else { sum };
        }
        scratch.give_back(up);
        Ok(x)
    }
}

impl Conv {
    fn forward(&self, x: &Map, scratch: &mut Scratch, relu: bool) -> Result<Map> {
        let Window { kernel: [kh, kw], stride, pad: [ph, pw] } = self.window;
        let (height, width) = ((x.height + 2 * ph - kh) / stride + 1, (x.width + 2 * pw - kw) / stride + 1);
        let taps = kh * kw * self.inputs;
        let mut out = scratch.map(height, width, self.outputs);
        let product = |a: &[f32], packed: &mut Vec<f32>, out: &mut [f32]| {
            gemm_packed_f32(a, &self.weight, packed, out)
                .map_err(|error| bad(format_args!("convolution: {error:?}")))
        };
        if kh * kw == 1 {
            product(&x.data, &mut scratch.packed, &mut out.data)?;
        } else {
            for (tile, out) in out.data.chunks_mut(TILE * self.outputs).enumerate() {
                let pixels = out.len() / self.outputs;
                scratch.windows.resize(TILE * taps, 0.0);
                let windows = &mut scratch.windows[..pixels * taps];
                for (i, taps) in windows.chunks_exact_mut(taps).enumerate() {
                    let at = tile * TILE + i;
                    self.gather(x, at / width * stride, at % width * stride, taps);
                }
                product(windows, &mut scratch.packed, out)?;
            }
        }
        for pixel in out.data.chunks_exact_mut(self.outputs) {
            for (value, bias) in pixel.iter_mut().zip(&self.bias) {
                let sum = *value + bias;
                *value = if relu { sum.max(0.0) } else { sum };
            }
        }
        Ok(out)
    }

    /// Copies the window whose padded origin is (`top`, `left`), zeros outside the picture.
    fn gather(&self, x: &Map, top: usize, left: usize, taps: &mut [f32]) {
        let Window { kernel: [_, kw], pad: [ph, pw], .. } = self.window;
        let row = kw * x.channels;
        // Window columns inside the picture.
        let from = pw.saturating_sub(left);
        let to = (x.width + pw - left).min(kw);
        for (ky, taps) in taps.chunks_exact_mut(row).enumerate() {
            let Some(y) = (top + ky).checked_sub(ph).filter(|y| *y < x.height) else {
                taps.fill(0.0);
                continue;
            };
            let start = (y * x.width + left + from - pw) * x.channels;
            let (a, b) = (from * x.channels, to * x.channels);
            taps[..a].fill(0.0);
            taps[a..b].copy_from_slice(&x.data[start..start + b - a]);
            taps[b..].fill(0.0);
        }
    }
}

/// 3x3, stride 2, no padding.
fn max_pool(x: &Map, scratch: &mut Scratch) -> Map {
    let c = x.channels;
    let mut out = scratch.map((x.height - 3) / 2 + 1, (x.width - 3) / 2 + 1, c);
    let width = out.width;
    for (i, out) in out.data.chunks_exact_mut(c).enumerate() {
        let (top, left) = (i / width * 2, i % width * 2);
        out.fill(f32::NEG_INFINITY);
        for y in top..top + 3 {
            let start = (y * x.width + left) * c;
            for pixel in x.data[start..start + 3 * c].chunks_exact(c) {
                for (out, value) in out.iter_mut().zip(pixel) { *out = out.max(*value) }
            }
        }
    }
    out
}

struct Weights<'a> {
    header: &'a MlxSafetensorsHeader,
    seen: HashSet<String>,
}

impl Weights<'_> {
    fn check(&mut self, name: &str, dtype: MlxDType, shape: &[usize]) -> Result<()> {
        let entry = self.header.tensor(name).ok_or_else(|| bad(format_args!("missing tensor {name}")))?;
        if entry.dtype != dtype || !entry.shape.iter().copied().eq(shape.iter().map(|n| *n as u64)) {
            return Err(bad(format_args!("tensor {name} is {:?} {:?}, expected {dtype:?} {shape:?}", entry.dtype, entry.shape)));
        }
        self.seen.insert(name.to_string());
        Ok(())
    }

    fn tensor(&mut self, name: &str, shape: &[usize]) -> Result<Vec<f32>> {
        self.check(name, MlxDType::F32, shape)?;
        let bytes = self.header.read_tensor_bytes(name)?;
        let values: Vec<f32> = bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        if !values.iter().all(|v| v.is_finite()) {
            return Err(bad(format_args!("tensor {name} has a value that is not finite")));
        }
        Ok(values)
    }

    /// Scales the `outputs` rows of `weight` by the batch norm `name` and returns its bias.
    fn fold_norm(&mut self, name: &str, weight: &mut [f32], outputs: usize) -> Result<Vec<f32>> {
        let gamma = self.tensor(&format!("{name}.weight"), &[outputs])?;
        let beta = self.tensor(&format!("{name}.bias"), &[outputs])?;
        let mean = self.tensor(&format!("{name}.running_mean"), &[outputs])?;
        let var = self.tensor(&format!("{name}.running_var"), &[outputs])?;
        self.check(&format!("{name}.num_batches_tracked"), MlxDType::I64, &[])?;
        if var.iter().any(|v| *v < 0.0) {
            return Err(bad(format_args!("batch norm {name} has a negative variance")));
        }
        let row = weight.len() / outputs;
        let mut finite = true;
        let folded = weight.chunks_exact_mut(row).enumerate().map(|(i, row)| {
            let scale = gamma[i] / (var[i] + BN_EPS).sqrt();
            row.iter_mut().for_each(|w| *w *= scale);
            let bias = beta[i] - mean[i] * scale;
            finite &= scale.is_finite() && bias.is_finite() && row.iter().all(|w| w.is_finite());
            bias
        }).collect();
        // Finite parts can still overflow together, and a ReLU would hide the NaN later.
        if !finite { return Err(bad(format_args!("batch norm {name} overflows its weights"))) }
        Ok(folded)
    }

    fn kernel(&mut self, name: &str, inputs: usize, outputs: usize, [kh, kw]: [usize; 2]) -> Result<Vec<f32>> {
        let source = self.tensor(name, &[outputs, inputs, kh, kw])?;
        let mut weight = Vec::with_capacity(source.len());
        for filter in source.chunks_exact(inputs * kh * kw) {
            for tap in 0..kh * kw {
                weight.extend((0..inputs).map(|c| filter[c * kh * kw + tap]));
            }
        }
        Ok(weight)
    }

    fn conv(&mut self, name: &str, inputs: usize, outputs: usize, window: Window) -> Result<Conv> {
        let mut weight = self.kernel(&format!("{name}.conv.weight"), inputs, outputs, window.kernel)?;
        let bias = self.fold_norm(&format!("{name}.bn"), &mut weight, outputs)?;
        Conv::new(window, inputs, outputs, weight, bias)
    }

    fn branches(&mut self, name: &str, inputs: usize, specs: &[&[(usize, Window)]]) -> Result<Vec<Vec<Conv>>> {
        specs.iter().enumerate().map(|(i, chain)| {
            let mut inputs = inputs;
            chain.iter().enumerate().map(|(j, &(outputs, window))| {
                let name = if chain.len() == 1 { format!("{name}.branch{i}") } else { format!("{name}.branch{i}.{j}") };
                let conv = self.conv(&name, inputs, outputs, window);
                inputs = outputs;
                conv
            }).collect()
        }).collect()
    }

    fn residual(&mut self, name: &str, channels: usize, scale: f32, relu: bool, specs: &[&[(usize, Window)]]) -> Result<Layer> {
        let branches = self.branches(name, channels, specs)?;
        let joined = specs.iter().map(|chain| chain[chain.len() - 1].0).sum();
        let mut weight = self.kernel(&format!("{name}.conv2d.weight"), joined, channels, [1, 1])?;
        let mut bias = self.tensor(&format!("{name}.conv2d.bias"), &[channels])?;
        weight.iter_mut().chain(&mut bias).for_each(|v| *v *= scale);
        let up = Conv::new(POINT, joined, channels, weight, bias)?;
        Ok(Layer::Residual(Residual { branches, up, relu }))
    }

    fn reduction(&mut self, name: &str, inputs: usize, specs: &[&[(usize, Window)]]) -> Result<Layer> {
        Ok(Layer::Reduction(Reduction { branches: self.branches(name, inputs, specs)? }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// The checkpoint, on machines that have it.
    fn installed() -> Option<FaceNet> {
        let home = std::env::var_os("MAKEPAD_HOME").filter(|home| !home.is_empty()).map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".makepad")))?;
        let path = home.join("weights/face/facenet-vggface2/facenet_20180402_114759_vggface2.safetensors");
        if !path.exists() {
            eprintln!("facenet: no checkpoint on this machine, not checked");
            return None;
        }
        Some(FaceNet::load(path).unwrap())
    }

    /// A drawn face: skin tone, proportions and a full beard differ per person.
    fn drawn_face(person: usize, dx: f32, light: f32) -> Vec<u8> {
        let (skin, hair, wide, eyes, mouth): ([f32; 3], [f32; 3], f32, f32, f32) = [
            ([226.0, 178.0, 150.0], [60.0, 38.0, 24.0], 0.33, 0.13, 0.10),
            ([112.0, 74.0, 52.0], [18.0, 16.0, 18.0], 0.27, 0.10, 0.15),
        ][person];
        let mut rgb = Vec::with_capacity(200 * 200 * 3);
        for y in 0..200 {
            for x in 0..200 {
                let (u, v) = ((x as f32 - dx) / 200.0 - 0.5, y as f32 / 200.0 - 0.5);
                let inside = |cx: f32, cy: f32, rx: f32, ry: f32| ((u - cx) / rx).powi(2) + ((v - cy) / ry).powi(2) < 1.0;
                let side = eyes.copysign(u);
                let color = if person == 1 && inside(0.0, 0.27, 0.22, 0.17) && !inside(0.0, 0.2, 0.13, 0.03) { hair }
                    else if inside(side, -0.08, 0.018, 0.02) { [20.0, 20.0, 24.0] }
                    else if inside(side, -0.08, 0.05, 0.024) { [240.0, 240.0, 238.0] }
                    else if inside(side, -0.15, 0.07, 0.012) { hair }
                    else if inside(0.0, 0.2, mouth, 0.025) { [150.0, 60.0, 62.0] }
                    else if inside(0.0, 0.07, 0.03, 0.02) { skin.map(|c| c * 0.7) }
                    else if inside(0.0, 0.02, wide, 0.42) && v > -0.27 { skin.map(|c| c * (1.0 - u.abs() * 0.8)) }
                    else if inside(0.0, -0.08, wide + 0.05, 0.4) { hair }
                    else { [190.0, 194.0, 200.0] };
                rgb.extend(color.map(|c| (c * light).clamp(0.0, 255.0) as u8));
            }
        }
        rgb
    }

    #[test]
    fn the_checkpoint_tells_two_faces_apart() {
        let Some(mut net) = installed() else { return };
        let a = net.embed_crop(&drawn_face(0, 0.0, 1.0), 200, 200).unwrap();
        let norm = a.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5, "{norm}");
        assert_eq!(a, net.embed_crop(&drawn_face(0, 0.0, 1.0), 200, 200).unwrap());
        let start = Instant::now();
        let moved = net.embed_crop(&drawn_face(0, 4.0, 0.9), 200, 200).unwrap();
        let took = start.elapsed();
        // The buffers are warm by now.
        let rgb = drawn_face(1, 0.0, 1.0);
        let mut other = [0.0; FACENET_EMBEDDING];
        let allocations = crate::test_alloc::measured(|| other = net.embed_crop(&rgb, 200, 200).unwrap());
        assert_eq!(allocations, 0);
        eprintln!("facenet: same {:.3}, other {:.3}, {took:?}", similarity(&a, &moved), similarity(&a, &other));
        assert!(similarity(&a, &moved) > 0.9, "{}", similarity(&a, &moved));
        assert!(similarity(&a, &other) < 0.5, "{}", similarity(&a, &other));
        assert!(net.embed(&[0.0; 3]).is_err());
        assert!(net.embed(&vec![f32::NAN; FACENET_INPUT * FACENET_INPUT * 3]).is_err());
    }

    /// A small network of every layer kind, no checkpoint needed.
    fn small() -> FaceNet {
        let conv = |window: Window, inputs: usize, outputs: usize| {
            let [kh, kw] = window.kernel;
            let weight = (0..outputs * kh * kw * inputs).map(|i| ((i * 7919 % 211) as f32 - 100.0) / 2048.0).collect();
            Conv::new(window, inputs, outputs, weight, vec![0.01; outputs]).unwrap()
        };
        FaceNet {
            layers: vec![
                Layer::Conv(conv(HALF, 3, 8)),
                Layer::MaxPool,
                Layer::Residual(Residual { branches: vec![vec![conv(POINT, 8, 4)], vec![conv(POINT, 8, 4), conv(SAME, 4, 4)]], up: conv(POINT, 8, 8), relu: true }),
                Layer::Reduction(Reduction { branches: vec![vec![conv(HALF, 8, 6)], vec![conv(POINT, 8, 4), conv(HALF, 4, 6)]] }),
            ],
            head: (0..FACENET_EMBEDDING * 20).map(|i| ((i * 31 % 17) as f32 - 8.0) / 16.0).collect(),
            head_bias: vec![0.0; FACENET_EMBEDDING],
            scratch: Scratch::default(),
        }
    }

    #[test]
    fn a_warm_embedding_allocates_nothing() {
        let mut net = small();
        let rgb = drawn_face(0, 0.0, 1.0);
        let face = FaceBox::new(20.0, 10.0, 180.0, 190.0);
        let cold = [net.embed_face(&rgb, 200, 200, face).unwrap(), net.embed_crop(&rgb, 200, 200).unwrap()];
        let mut warm = [[0.0; FACENET_EMBEDDING]; 2];
        let allocations = crate::test_alloc::measured(|| {
            warm = [net.embed_face(&rgb, 200, 200, face).unwrap(), net.embed_crop(&rgb, 200, 200).unwrap()];
        });
        assert_eq!(allocations, 0);
        assert_eq!(warm, cold);
    }

    /// A long thin picture is resampled row by row: no buffer grows with rows times the input side.
    #[test]
    fn a_long_thin_picture_needs_little_memory() {
        let (width, height) = (20, 60_000);
        let rgb: Vec<u8> = (0..width * height * 3).map(|i| (i / (width * 3) * 255 / height) as u8).collect();
        let (mut scratch, mut out) = (CropScratch::default(), vec![0.0; INPUT_LEN]);
        crop_into(&rgb, width, height, FaceBox::new(0.0, 0.0, width as f32, height as f32), &mut scratch, &mut out).unwrap();
        assert!(scratch.rows.weights.len() < height * 3 && scratch.line.len() == ROW_LEN);
        for (y, row) in out.chunks_exact(ROW_LEN).enumerate() {
            let want = (y as f32 + 0.5) / FACENET_INPUT as f32 * 255.0 - 0.5;
            assert!(row.iter().all(|v| (v * 128.0 + 127.5 - want).abs() < 1.5), "{y}: {} {want}", row[0] * 128.0 + 127.5);
        }
    }

    /// Every window shape of the network against the textbook sum.
    #[test]
    fn convolutions_match_the_direct_sum() {
        let (height, width, inputs, outputs) = (9, 8, 3, 5);
        let value = |i: usize| ((i * 7919 % 211) as f32 - 105.0) / 64.0;
        let x = Map { height, width, channels: inputs, data: (0..height * width * inputs).map(value).collect() };
        for window in [POINT, VALID, SAME, HALF, window([1, 7], 1, [0, 3]), window([7, 1], 1, [3, 0]), window([1, 3], 1, [0, 1]), window([3, 1], 1, [1, 0])] {
            let [kh, kw] = window.kernel;
            let weight: Vec<f32> = (0..outputs * kh * kw * inputs).map(|i| value(i + 5)).collect();
            let conv = Conv::new(window, inputs, outputs, weight.clone(), (0..outputs).map(value).collect()).unwrap();
            let out = conv.forward(&x, &mut Scratch::default(), false).unwrap();
            assert_eq!(out.data.len(), out.height * out.width * outputs);
            for (i, got) in out.data.iter().enumerate() {
                let (o, at) = (i % outputs, i / outputs);
                let mut want = conv.bias[o];
                for ky in 0..kh { for kx in 0..kw {
                    let y = (at / out.width * window.stride + ky).wrapping_sub(window.pad[0]);
                    let x_at = (at % out.width * window.stride + kx).wrapping_sub(window.pad[1]);
                    if y >= height || x_at >= width { continue }
                    for c in 0..inputs {
                        want += x.data[(y * width + x_at) * inputs + c] * weight[((o * kh + ky) * kw + kx) * inputs + c];
                    }
                } }
                assert!((got - want).abs() < 1e-3, "{:?} at {i}: {got} {want}", window.kernel);
            }
        }
    }

    #[test]
    fn crops_keep_place_and_scale() {
        // Red rises to the right, green downward.
        let (width, height) = (320, 240);
        let rgb: Vec<u8> = (0..width * height).flat_map(|i| [(i % width * 255 / width) as u8, (i / width) as u8, 7]).collect();
        let input = face_crop(&rgb, width, height, FaceBox::new(80.0, 60.0, 240.0, 180.0)).unwrap();
        assert_eq!(input.len(), FACENET_INPUT * FACENET_INPUT * 3);
        let pixel = |x: usize, y: usize| { let at = (y * FACENET_INPUT + x) * 3; [input[at], input[at + 1], input[at + 2]].map(|v| v * 128.0 + 127.5) };
        // The box and a tenth of its size on each side: x 64..256, y 48..192.
        let (left, right) = (pixel(0, 0), pixel(159, 159));
        assert!((left[0] - 51.0).abs() < 2.0 && (left[1] - 48.0).abs() < 2.0 && (left[2] - 7.0).abs() < 0.01, "{left:?}");
        assert!((right[0] - 203.0).abs() < 2.0 && (right[1] - 191.0).abs() < 2.0, "{right:?}");
        // Over the edge is clipped, outside and tiny and broken boxes are refused.
        assert!(face_crop(&rgb, width, height, FaceBox::new(-40.0, -40.0, 60.0, 60.0)).is_ok());
        for (x0, x1) in [(400.0, 500.0), (10.0, 25.0), (60.0, 10.0), (f32::NAN, 90.0)] {
            assert!(face_crop(&rgb, width, height, FaceBox::new(x0, 10.0, x1, 90.0)).is_err(), "{x0}..{x1}");
        }
        // The margin of a box beside the picture reaches in, the face does not. Neither does a
        // sliver of one, and finite corners can be infinitely far apart.
        for face in [
            FaceBox::new(321.0, 40.0, 361.0, 80.0), FaceBox::new(-41.0, 40.0, -1.0, 80.0), FaceBox::new(40.0, 241.0, 80.0, 281.0),
            FaceBox::new(301.0, 40.0, 361.0, 80.0), FaceBox::new(40.0, -40.0, 80.0, 19.0),
            FaceBox::new(f32::MIN, 40.0, f32::MAX, 80.0), FaceBox::new(40.0, 40.0, 80.0, f32::INFINITY),
        ] {
            assert!(face_crop(&rgb, width, height, face).is_err(), "{face:?}");
        }
        assert!(face_crop(&rgb, width, height, FaceBox::new(300.0, 40.0, 361.0, 80.0)).is_ok());
        let mut net = small();
        for (w, h) in [(1, 1), (19, 40), (40, 19), (0, 0)] {
            assert!(net.embed_crop(&rgb[..w * h * 3], w, h).is_err(), "{w}x{h}");
        }
        assert!(net.embed_crop(&rgb[..20 * 20 * 3], 20, 20).is_ok());
        assert!(face_crop(&rgb[1..], width, height, FaceBox::new(80.0, 60.0, 240.0, 180.0)).is_err());
    }

    #[test]
    fn landmarks_frame_the_face() {
        let front = FaceBox::from_landmarks([379.0, 294.0], [449.0, 294.0], [414.0, 334.0]).unwrap();
        assert!(front.x0 < 340.0 && front.x1 > 490.0 && front.y0 < 230.0 && front.y1 > 400.0, "{front:?}");
        // Turned to the side the eyes close up; the size holds.
        let side = FaceBox::from_landmarks([400.0, 294.0], [415.0, 294.0], [430.0, 334.0]).unwrap();
        assert!(side.x1 - side.x0 > (front.x1 - front.x0) * 0.8, "{side:?}");
        assert_eq!(FaceBox::from_landmarks([5.0; 2], [5.0; 2], [5.0; 2]), None);
        assert_eq!(FaceBox::from_landmarks([f32::NAN; 2], [5.0; 2], [9.0; 2]), None);
    }

    /// `last_bn` goes through the same fold.
    #[test]
    fn a_batch_norm_that_overflows_is_refused() {
        let path = std::env::temp_dir().join(format!("facenet-fold-{}.safetensors", std::process::id()));
        for (gamma, beta, mean, var, weight, good) in [
            (2.0, 1.0, 3.0, 1.0, 0.5, true),
            (f32::MAX, 0.0, 0.0, 0.0, 0.0, false),
            (1e30, 0.0, 0.0, 1.0, 1e30, false),
            (1e30, 0.0, 1e30, 1.0, 0.0, false),
        ] {
            let header = r#"{"n.weight":{"dtype":"F32","shape":[1],"data_offsets":[0,4]},"n.bias":{"dtype":"F32","shape":[1],"data_offsets":[4,8]},"n.running_mean":{"dtype":"F32","shape":[1],"data_offsets":[8,12]},"n.running_var":{"dtype":"F32","shape":[1],"data_offsets":[12,16]},"n.num_batches_tracked":{"dtype":"I64","shape":[],"data_offsets":[16,24]}}"#;
            let mut file = (header.len() as u64).to_le_bytes().to_vec();
            file.extend(header.as_bytes());
            for value in [gamma, beta, mean, var, 0.0, 0.0] { file.extend(value.to_le_bytes()) }
            std::fs::write(&path, file).unwrap();
            let header = MlxSafetensorsHeader::load(&path).unwrap();
            let folded = Weights { header: &header, seen: HashSet::new() }.fold_norm("n", &mut [weight], 1);
            assert_eq!(folded.is_ok(), good, "{gamma} {mean} {weight}: {folded:?}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_checkpoint_that_is_not_facenet_is_refused() {
        let path = std::env::temp_dir().join(format!("facenet-bad-{}.safetensors", std::process::id()));
        for (header, bytes, says) in [
            (r#"{"a":{"dtype":"F32","shape":[1],"data_offsets":[0,4]}}"#.to_string(), 4, "missing tensor conv2d_1a.conv.weight"),
            (r#"{"conv2d_1a.conv.weight":{"dtype":"F32","shape":[32,3,1,1],"data_offsets":[0,384]}}"#.to_string(), 384, "expected F32 [32, 3, 3, 3]"),
            (r#"{"conv2d_1a.conv.weight":{"dtype":"F32","shape":[32,3,3,3],"data_offsets":[0,3456]}}"#.to_string(), 3456, "not finite"),
        ] {
            let mut file = (header.len() as u64).to_le_bytes().to_vec();
            file.extend(header.as_bytes());
            file.resize(file.len() + bytes, 0xff);
            std::fs::write(&path, file).unwrap();
            let error = FaceNet::load(&path).err().unwrap().to_string();
            assert!(error.contains(says), "{error}");
        }
        std::fs::remove_file(&path).unwrap();
    }
}
