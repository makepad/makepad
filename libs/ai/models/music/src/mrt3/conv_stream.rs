//! Streaming 2D convolutions over `[T, F, C]` activations (channels fastest) for SpectroStream:
//! `semicausal` strided time + `SAME` frequency convs, `causal`-time / `same`-frequency
//! transposed convs, average pooling, nearest upsampling and ELU. Grouped layers keep each
//! group's channels contiguous, so the stereo split/recombine of the codec is a no-op in memory.

use crate::{DiffusionError, Result};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub struct Conv2dWeights {
    /// Forward conv layout: `[c_out, k_t, k_f, c_in_per_group]`
    /// Transpose conv layout (non-flipped scatter): `[c_in, k_t, k_f, c_out_per_group]`
    /// (input channel `ci` belongs to group `ci / c_in_per_group`).
    pub kernel: Vec<f32>,
    pub bias: Vec<f32>,
    pub k_t: usize,
    pub k_f: usize,
    pub c_in: usize,
    pub c_out: usize,
    pub groups: usize,
}

impl Conv2dWeights {
    pub fn cin_g(&self) -> usize {
        self.c_in / self.groups
    }

    pub fn cout_g(&self) -> usize {
        self.c_out / self.groups
    }

    pub(crate) fn check(&self, what: &str) -> Result<()> {
        let ok = self.groups > 0
            && self.k_t > 0
            && self.k_f > 0
            && self.c_in % self.groups == 0
            && self.c_out % self.groups == 0
            && self.c_in > 0
            && self.c_out > 0
            && self.bias.len() == self.c_out
            && self.kernel.len() == self.c_out * self.k_t * self.k_f * self.cin_g();
        if ok {
            Ok(())
        } else {
            Err(DiffusionError::model(format!(
                "mrt3 {what}: inconsistent conv weights (k={}x{}, c_in={}, c_out={}, groups={}, kernel={}, bias={})",
                self.k_t, self.k_f, self.c_in, self.c_out, self.groups, self.kernel.len(), self.bias.len()
            )))
        }
    }
}

/// JAX/Flax `Conv` kernel in group-major `[groups, k_t, k_f, c_in_g, c_out_g]` -> forward layout.
pub fn conv_weights_from_jax(
    jax: &[f32],
    groups: usize,
    (k_t, k_f): (usize, usize),
    (cin_g, cout_g): (usize, usize),
    bias: Vec<f32>,
) -> Result<Conv2dWeights> {
    let mut kernel = vec![0.0; jax.len()];
    if jax.len() != groups * k_t * k_f * cin_g * cout_g {
        return Err(DiffusionError::model("mrt3 conv kernel length mismatch"));
    }
    for g in 0..groups {
        for dt in 0..k_t {
            for df in 0..k_f {
                for ci in 0..cin_g {
                    for co in 0..cout_g {
                        let src = (((g * k_t + dt) * k_f + df) * cin_g + ci) * cout_g + co;
                        let dst = (((g * cout_g + co) * k_t + dt) * k_f + df) * cin_g + ci;
                        kernel[dst] = jax[src];
                    }
                }
            }
        }
    }
    let w = Conv2dWeights { kernel, bias, k_t, k_f, c_in: groups * cin_g, c_out: groups * cout_g, groups };
    w.check("conv")?;
    Ok(w)
}

/// JAX `ConvTranspose(transpose_kernel=False)` kernel in group-major
/// `[groups, k_t, k_f, c_in_g, c_out_g]` -> non-flipped scatter layout. JAX correlates the
/// stride-dilated input with the kernel as stored, which equals a scatter with the kernel
/// flipped `[::-1, ::-1]` along `(k_t, k_f)` (`spectrostream/load_weights.py:118`).
pub fn conv_transpose_weights_from_jax(
    jax: &[f32],
    groups: usize,
    (k_t, k_f): (usize, usize),
    (cin_g, cout_g): (usize, usize),
    bias: Vec<f32>,
) -> Result<Conv2dWeights> {
    if jax.len() != groups * k_t * k_f * cin_g * cout_g {
        return Err(DiffusionError::model("mrt3 conv-transpose kernel length mismatch"));
    }
    let mut kernel = vec![0.0; jax.len()];
    for g in 0..groups {
        for dt in 0..k_t {
            for df in 0..k_f {
                for ci in 0..cin_g {
                    for co in 0..cout_g {
                        let src = (((g * k_t + (k_t - 1 - dt)) * k_f + (k_f - 1 - df)) * cin_g + ci) * cout_g + co;
                        let dst = (((g * cin_g + ci) * k_t + dt) * k_f + df) * cout_g + co;
                        kernel[dst] = jax[src];
                    }
                }
            }
        }
    }
    let w = Conv2dWeights { kernel, bias, k_t, k_f, c_in: groups * cin_g, c_out: groups * cout_g, groups };
    w.check("conv-transpose")?;
    Ok(w)
}

#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Unified streaming 2D convolution implementing exact `sequence-layers` `semicausal` time padding:
/// `pad_left = k_t.saturating_sub(s_t)` (for `s_t=1`: `pad_left = k_t-1, pad_right = 0`;
/// for `k_t=4, s_t=2`: `pad_left = 2, pad_right = 1`, output `j` reads `[2j-2, 2j-1, 2j, 2j+1]`).
/// History ring always shifts from the tail of `[hist, chunk]`, supporting `t_in < pad_left` safely.
pub struct StreamingConv2d {
    weights: Arc<Conv2dWeights>,
    stride: (usize, usize),
    freq_in: usize,
    freq_out: usize,
    pad_left: usize,
    pad_fl: usize,
    hist: Vec<f32>,
    seq: Vec<f32>,
}

impl StreamingConv2d {
    pub fn new(weights: Conv2dWeights, stride: (usize, usize), freq_in: usize) -> Result<Self> {
        Self::new_shared(Arc::new(weights), stride, freq_in)
    }

    /// Same as [`Self::new`] over weights shared by every session of a loaded model.
    pub fn new_shared(weights: Arc<Conv2dWeights>, stride: (usize, usize), freq_in: usize) -> Result<Self> {
        weights.check("conv")?;
        if stride.0 == 0 || stride.1 == 0 || freq_in == 0 {
            return Err(DiffusionError::model("mrt3 conv: zero stride or frequency size"));
        }
        let freq_out = freq_in.div_ceil(stride.1);
        let pad_f = ((freq_out - 1) * stride.1 + weights.k_f).saturating_sub(freq_in);
        let pad_left = weights.k_t.saturating_sub(stride.0);
        let hist = vec![0.0; pad_left * freq_in * weights.c_in];
        Ok(Self { weights, stride, freq_in, freq_out, pad_left, pad_fl: pad_f / 2, hist, seq: Vec::new() })
    }

    pub fn freq_out(&self) -> usize {
        self.freq_out
    }

    pub fn c_out(&self) -> usize {
        self.weights.c_out
    }

    pub fn reset(&mut self) {
        self.hist.fill(0.0);
    }

    pub fn forward_chunk(&mut self, input: &[f32], t_in: usize, output: &mut Vec<f32>) -> Result<usize> {
        let w = &*self.weights;
        let (s_t, s_f) = self.stride;
        let slice = self.freq_in * w.c_in;
        if input.len() != t_in * slice || t_in % s_t != 0 {
            return Err(DiffusionError::model(format!(
                "mrt3 conv: input {} floats for t_in={t_in} x {slice} (stride {s_t})",
                input.len()
            )));
        }
        self.seq.clear();
        self.seq.extend_from_slice(&self.hist);
        self.seq.extend_from_slice(input);
        let t_out = t_in / s_t;
        let (cin_g, cout_g) = (w.cin_g(), w.cout_g());
        output.clear();
        output.resize(t_out * self.freq_out * w.c_out, 0.0);
        for j in 0..t_out {
            for fo in 0..self.freq_out {
                let orow = &mut output[(j * self.freq_out + fo) * w.c_out..][..w.c_out];
                for (co, o) in orow.iter_mut().enumerate() {
                    let ci0 = (co / cout_g) * cin_g;
                    let mut acc = w.bias[co];
                    for dt in 0..w.k_t {
                        let tt = j * s_t + dt;
                        for df in 0..w.k_f {
                            let Some(fi) = (fo * s_f + df).checked_sub(self.pad_fl) else { continue };
                            if fi >= self.freq_in {
                                continue;
                            }
                            let x = &self.seq[(tt * self.freq_in + fi) * w.c_in + ci0..][..cin_g];
                            let k = &w.kernel[((co * w.k_t + dt) * w.k_f + df) * cin_g..][..cin_g];
                            acc += dot(x, k);
                        }
                    }
                    *o = acc;
                }
            }
        }
        if self.pad_left > 0 {
            let start = self.seq.len() - self.pad_left * slice;
            self.hist.copy_from_slice(&self.seq[start..]);
        }
        Ok(t_out)
    }
}

/// Streaming 2D transposed convolution: `time_padding='causal'` (tail buffer width `k_t - s_t`)
/// and `freq_padding='same'` (`total_trim = k_f - s_f`, `trim_l = total_trim / 2`, `trim_r = total_trim - trim_l`).
pub struct StreamingConvTranspose2d {
    weights: Arc<Conv2dWeights>,
    stride: (usize, usize),
    freq_in: usize,
    freq_out: usize,
    f_raw: usize,
    trim_l: usize,
    tail_len: usize,
    tail: Vec<f32>, // [tail_len, f_raw, c_out]
    raw: Vec<f32>,
}

impl StreamingConvTranspose2d {
    pub fn new(weights: Conv2dWeights, stride: (usize, usize), freq_in: usize, freq_out: usize) -> Result<Self> {
        Self::new_shared(Arc::new(weights), stride, freq_in, freq_out)
    }

    /// Same as [`Self::new`] over weights shared by every session of a loaded model.
    pub fn new_shared(
        weights: Arc<Conv2dWeights>,
        stride: (usize, usize),
        freq_in: usize,
        freq_out: usize,
    ) -> Result<Self> {
        weights.check("conv-transpose")?;
        if stride.0 == 0 || stride.1 == 0 || freq_in == 0 || freq_out != freq_in * stride.1 || weights.k_f < stride.1 {
            return Err(DiffusionError::model(format!(
                "mrt3 conv-transpose: freq {freq_in} -> {freq_out} does not fit stride {stride:?}, k_f {}",
                weights.k_f
            )));
        }
        let f_raw = (freq_in - 1) * stride.1 + weights.k_f;
        let tail_len = weights.k_t.saturating_sub(stride.0);
        let tail = vec![0.0; tail_len * f_raw * weights.c_out];
        let trim_l = (weights.k_f - stride.1) / 2;
        Ok(Self { weights, stride, freq_in, freq_out, f_raw, trim_l, tail_len, tail, raw: Vec::new() })
    }

    pub fn c_out(&self) -> usize {
        self.weights.c_out
    }

    pub fn reset(&mut self) {
        self.tail.fill(0.0);
    }

    pub fn forward_chunk(&mut self, input: &[f32], t_in: usize, output: &mut Vec<f32>) -> Result<usize> {
        let w = &*self.weights;
        let (s_t, s_f) = self.stride;
        if input.len() != t_in * self.freq_in * w.c_in {
            return Err(DiffusionError::model(format!(
                "mrt3 conv-transpose: input {} floats for t_in={t_in}",
                input.len()
            )));
        }
        let t_out = t_in * s_t;
        let t_raw = (t_out + self.tail_len).max(if t_in == 0 { 0 } else { (t_in - 1) * s_t + w.k_t });
        let row = self.f_raw * w.c_out;
        self.raw.clear();
        self.raw.resize(t_raw.max(self.tail_len) * row, 0.0);
        self.raw[..self.tail.len()].copy_from_slice(&self.tail);
        let (cin_g, cout_g) = (w.cin_g(), w.cout_g());
        for ti in 0..t_in {
            for fi in 0..self.freq_in {
                let xs = &input[(ti * self.freq_in + fi) * w.c_in..][..w.c_in];
                for (ci, &x) in xs.iter().enumerate() {
                    if x == 0.0 {
                        continue;
                    }
                    let co0 = (ci / cin_g) * cout_g;
                    for dt in 0..w.k_t {
                        for df in 0..w.k_f {
                            let k = &w.kernel[((ci * w.k_t + dt) * w.k_f + df) * cout_g..][..cout_g];
                            let dst = &mut self.raw[(ti * s_t + dt) * row + (fi * s_f + df) * w.c_out + co0..][..cout_g];
                            for (d, kv) in dst.iter_mut().zip(k) {
                                *d += x * kv;
                            }
                        }
                    }
                }
            }
        }
        output.clear();
        output.resize(t_out * self.freq_out * w.c_out, 0.0);
        for to in 0..t_out {
            for fo in 0..self.freq_out {
                let src = &self.raw[to * row + (fo + self.trim_l) * w.c_out..][..w.c_out];
                let dst = &mut output[(to * self.freq_out + fo) * w.c_out..][..w.c_out];
                for ((d, s), b) in dst.iter_mut().zip(src).zip(&w.bias) {
                    *d = s + b;
                }
            }
        }
        let tail_end = t_out * row + self.tail.len();
        self.tail.copy_from_slice(&self.raw[t_out * row..tail_end]);
        Ok(t_out)
    }
}

/// `ELU(x) = x` for `x > 0`, else `exp(x) - 1` (as `exp_m1`, JAX's `expm1`).
pub fn elu_inplace(x: &mut [f32]) {
    for v in x.iter_mut() {
        if *v <= 0.0 {
            *v = v.exp_m1();
        }
    }
}

/// Non-overlapping average pool with window = stride over `[t_in, f_in, c]`.
pub fn avg_pool_2d(input: &[f32], t_in: usize, f_in: usize, c: usize, stride: (usize, usize), out: &mut Vec<f32>) {
    let (s_t, s_f) = stride;
    let (t_out, f_out) = (t_in / s_t, f_in / s_f);
    let scale = 1.0 / (s_t * s_f) as f32;
    out.clear();
    out.resize(t_out * f_out * c, 0.0);
    for to in 0..t_out {
        for fo in 0..f_out {
            let dst = &mut out[(to * f_out + fo) * c..][..c];
            for dt in 0..s_t {
                for df in 0..s_f {
                    let src = &input[((to * s_t + dt) * f_in + fo * s_f + df) * c..][..c];
                    for (d, s) in dst.iter_mut().zip(src) {
                        *d += s;
                    }
                }
            }
            for d in dst.iter_mut() {
                *d *= scale;
            }
        }
    }
}

/// Nearest-neighbour upsample of `[t_in, f_in, c]` by `stride`.
pub fn upsample_nearest_2d(input: &[f32], t_in: usize, f_in: usize, c: usize, stride: (usize, usize), out: &mut Vec<f32>) {
    let (s_t, s_f) = stride;
    let f_out = f_in * s_f;
    out.clear();
    out.resize(t_in * s_t * f_out * c, 0.0);
    for to in 0..t_in * s_t {
        for fo in 0..f_out {
            let src = &input[((to / s_t) * f_in + fo / s_f) * c..][..c];
            out[(to * f_out + fo) * c..][..c].copy_from_slice(src);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mrt3::ops::splitmix64;

    fn randn(rng: &mut u64, n: usize, scale: f32) -> Vec<f32> {
        (0..n).map(|_| ((splitmix64(rng) >> 40) as f32 / (1u64 << 24) as f32 * 2.0 - 1.0) * scale).collect()
    }

    fn weights(rng: &mut u64, k: (usize, usize), c_in: usize, c_out: usize, groups: usize) -> Conv2dWeights {
        let kernel = randn(rng, c_out * k.0 * k.1 * c_in / groups, 0.5);
        let bias = randn(rng, c_out, 0.1);
        Conv2dWeights { kernel, bias, k_t: k.0, k_f: k.1, c_in, c_out, groups }
    }

    /// Offline conv: `out[j][fo] = b + Σ x[j s_t + dt - pad_t][fo s_f + df - pad_f] w` (zeros outside).
    #[allow(clippy::too_many_arguments)]
    fn conv_ref(x: &[f32], t: usize, f: usize, w: &Conv2dWeights, s: (usize, usize), pad: (usize, usize), out_tf: (usize, usize), bias: bool) -> Vec<f32> {
        let (cin_g, cout_g) = (w.cin_g(), w.cout_g());
        let mut out = vec![0.0; out_tf.0 * out_tf.1 * w.c_out];
        for j in 0..out_tf.0 {
            for fo in 0..out_tf.1 {
                for co in 0..w.c_out {
                    let g = co / cout_g;
                    let mut acc = if bias { w.bias[co] as f64 } else { 0.0 };
                    for dt in 0..w.k_t {
                        for df in 0..w.k_f {
                            let (ti, fi) = ((j * s.0 + dt) as isize - pad.0 as isize, (fo * s.1 + df) as isize - pad.1 as isize);
                            if ti < 0 || fi < 0 || ti as usize >= t || fi as usize >= f {
                                continue;
                            }
                            for ci in 0..cin_g {
                                let xv = x[(ti as usize * f + fi as usize) * w.c_in + g * cin_g + ci];
                                acc += (xv * w.kernel[((co * w.k_t + dt) * w.k_f + df) * cin_g + ci]) as f64;
                            }
                        }
                    }
                    out[(j * out_tf.1 + fo) * w.c_out + co] = acc as f32;
                }
            }
        }
        out
    }

    /// Full (uncropped) scatter of the whole sequence with the non-flipped layout.
    fn scatter_full(y: &[f32], t: usize, f: usize, w: &Conv2dWeights, s: (usize, usize)) -> (Vec<f32>, usize, usize) {
        let (tr, fr) = ((t - 1) * s.0 + w.k_t, (f - 1) * s.1 + w.k_f);
        let (cin_g, cout_g) = (w.cin_g(), w.cout_g());
        let mut raw = vec![0.0f32; tr * fr * w.c_out];
        for ti in 0..t {
            for fi in 0..f {
                for ci in 0..w.c_in {
                    let g = ci / cin_g;
                    for dt in 0..w.k_t {
                        for df in 0..w.k_f {
                            for co in 0..cout_g {
                                raw[((ti * s.0 + dt) * fr + fi * s.1 + df) * w.c_out + g * cout_g + co] +=
                                    y[(ti * f + fi) * w.c_in + ci] * w.kernel[((ci * w.k_t + dt) * w.k_f + df) * cout_g + co];
                            }
                        }
                    }
                }
            }
        }
        (raw, tr, fr)
    }

    fn max_err(a: &[f32], b: &[f32]) -> f32 {
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max)
    }

    #[test]
    fn streaming_conv2d_matches_batch_semicausal_strided_and_grouped() {
        let mut rng = 3u64;
        // (kernel, stride, c_in, c_out, groups, freq_in, t per chunk)
        let cases = [
            ((7, 7), (1, 1), 4, 4, 2, 12, 4), // base_conv_first shape: t_in=4 < pad_left=6
            ((3, 3), (1, 1), 3, 5, 1, 10, 1), // bottleneck shape: t_in=1 < pad_left=2
            ((4, 4), (2, 2), 4, 6, 2, 10, 4), // encoder_5: pad_left=2, pad_right=1
            ((4, 3), (2, 1), 6, 4, 1, 5, 2),  // encoder_6
            ((3, 6), (1, 3), 4, 4, 2, 12, 4), // SAME freq with asymmetric pad
        ];
        const CHUNKS: usize = 6;
        for (case, &(k, s, c_in, c_out, groups, f, t_chunk)) in cases.iter().enumerate() {
            let w = weights(&mut rng, k, c_in, c_out, groups);
            let mut conv = StreamingConv2d::new(w.clone(), s, f).unwrap();
            let t_total = CHUNKS * t_chunk;
            let x = randn(&mut rng, t_total * f * c_in, 1.0);
            let f_out = f.div_ceil(s.1);
            let pad_f = ((f_out - 1) * s.1 + k.1).saturating_sub(f) / 2;
            let reference = conv_ref(&x, t_total, f, &w, s, (k.0.saturating_sub(s.0), pad_f), (t_total / s.0, f_out), true);
            let mut streamed = Vec::new();
            let mut out = Vec::new();
            for c in 0..CHUNKS {
                let n = conv.forward_chunk(&x[c * t_chunk * f * c_in..(c + 1) * t_chunk * f * c_in], t_chunk, &mut out).unwrap();
                assert_eq!(n, t_chunk / s.0, "case {case}: chunk output steps");
                streamed.extend_from_slice(&out);
            }
            let err = max_err(&streamed, &reference);
            assert!(err < 1e-5, "case {case}: streaming vs batch semicausal conv err {err}");
            conv.reset();
            conv.forward_chunk(&x[..t_chunk * f * c_in], t_chunk, &mut out).unwrap();
            assert_eq!(out[..], streamed[..out.len()], "case {case}: reset clears the history");
        }
        // End-of-pair phase for k_t=4, s_t=2: an impulse at time p reaches output j iff 2j-2 <= p <= 2j+1.
        let mut w = weights(&mut rng, (4, 1), 1, 1, 1);
        w.kernel.iter_mut().for_each(|v| *v = 1.0);
        w.bias[0] = 0.0;
        for p in 0..8 {
            let mut conv = StreamingConv2d::new(w.clone(), (2, 1), 1).unwrap();
            let mut x = vec![0.0; 8];
            x[p] = 1.0;
            let mut out = Vec::new();
            conv.forward_chunk(&x, 8, &mut out).unwrap();
            for (j, v) in out.iter().enumerate() {
                let expect = p + 2 >= 2 * j && p <= 2 * j + 1;
                assert_eq!(*v, if expect { 1.0 } else { 0.0 }, "impulse at {p}, output {j}");
            }
        }
    }

    #[test]
    fn streaming_conv_transpose2d_matches_batch_and_adjoint_property() {
        let mut rng = 5u64;
        // (kernel, stride, c_in, c_out, groups, freq_in, t per chunk, expected (trim_l, trim_r))
        let cases = [((4, 4), (2, 2), 4, 6, 2, 5, 1, (1, 1)), ((3, 6), (1, 3), 3, 2, 1, 4, 2, (1, 2)), ((4, 3), (2, 1), 4, 4, 1, 5, 1, (1, 1))];
        const CHUNKS: usize = 5;
        for (case, &(k, s, c_in, c_out, groups, f, t_chunk, trims)) in cases.iter().enumerate() {
            let w = weights(&mut rng, k, c_in, c_out, groups);
            let mut convt = StreamingConvTranspose2d::new(w.clone(), s, f, f * s.1).unwrap();
            let trim_l = (k.1 - s.1) / 2;
            assert_eq!((trim_l, k.1 - s.1 - trim_l), trims, "case {case}: same-freq trims");
            let t_total = CHUNKS * t_chunk;
            let y = randn(&mut rng, t_total * f * c_in, 1.0);
            let (raw, _, fr) = scatter_full(&y, t_total, f, &w, s);
            let (t_out, f_out) = (t_total * s.0, f * s.1);
            let mut reference = vec![0.0; t_out * f_out * c_out];
            for to in 0..t_out {
                for fo in 0..f_out {
                    for co in 0..c_out {
                        reference[(to * f_out + fo) * c_out + co] = raw[(to * fr + fo + trim_l) * c_out + co] + w.bias[co];
                    }
                }
            }
            let (mut streamed, mut out) = (Vec::new(), Vec::new());
            for c in 0..CHUNKS {
                let n = convt.forward_chunk(&y[c * t_chunk * f * c_in..(c + 1) * t_chunk * f * c_in], t_chunk, &mut out).unwrap();
                assert_eq!(n, t_chunk * s.0);
                streamed.extend_from_slice(&out);
            }
            let err = max_err(&streamed, &reference);
            assert!(err < 1e-5, "case {case}: streaming vs batch causal transposed conv err {err}");

            // Linear adjoint: <ConvT(y), z> == <y, Conv(z)> where Conv reads the same memory as
            // `[c_out' = c_in, k_t, k_f, c_in'_g = c_out_g]` with no flip, pad (0, trim_l).
            let mut w0 = w.clone();
            w0.bias.iter_mut().for_each(|b| *b = 0.0);
            let mut convt0 = StreamingConvTranspose2d::new(w0.clone(), s, f, f_out).unwrap();
            let mut ct = Vec::new();
            for c in 0..CHUNKS {
                convt0.forward_chunk(&y[c * t_chunk * f * c_in..(c + 1) * t_chunk * f * c_in], t_chunk, &mut out).unwrap();
                ct.extend_from_slice(&out);
            }
            let z = randn(&mut rng, t_out * f_out * c_out, 1.0);
            let adj = Conv2dWeights { c_in: c_out, c_out: c_in, bias: vec![0.0; c_in], ..w0.clone() };
            let conv_z = conv_ref(&z, t_out, f_out, &adj, s, (0, trim_l), (t_total, f), false);
            let lhs: f64 = ct.iter().zip(&z).map(|(a, b)| (*a as f64) * (*b as f64)).sum();
            let rhs: f64 = y.iter().zip(&conv_z).map(|(a, b)| (*a as f64) * (*b as f64)).sum();
            assert!((lhs - rhs).abs() < 1e-4 * (1.0 + lhs.abs()), "case {case}: adjoint {lhs} vs {rhs}");
        }

        // JAX flip adapter: correlating the stride-dilated, (k-1)-padded input with the JAX kernel
        // as stored equals the full scatter with the converted (flipped) kernel.
        let (k, s, cin_g, cout_g, groups, t, f) = ((4, 3), (2, 2), 2, 3, 2, 3, 4);
        let jax = randn(&mut rng, groups * k.0 * k.1 * cin_g * cout_g, 1.0);
        let w = conv_transpose_weights_from_jax(&jax, groups, k, (cin_g, cout_g), vec![0.0; groups * cout_g]).unwrap();
        let y = randn(&mut rng, t * f * groups * cin_g, 1.0);
        let (raw, tr, fr) = scatter_full(&y, t, f, &w, s);
        let c_out = groups * cout_g;
        for p in 0..tr {
            for q in 0..fr {
                for g in 0..groups {
                    for co in 0..cout_g {
                        let mut acc = 0.0f32;
                        for dt in 0..k.0 {
                            for df in 0..k.1 {
                                // dilated+padded input index (p + dt - (k_t-1), q + df - (k_f-1)) must land on a stride point
                                let (a, b) = ((p + dt) as isize - (k.0 - 1) as isize, (q + df) as isize - (k.1 - 1) as isize);
                                if a < 0 || b < 0 || a as usize % s.0 != 0 || b as usize % s.1 != 0 {
                                    continue;
                                }
                                let (ti, fi) = (a as usize / s.0, b as usize / s.1);
                                if ti >= t || fi >= f {
                                    continue;
                                }
                                for ci in 0..cin_g {
                                    acc += y[(ti * f + fi) * groups * cin_g + g * cin_g + ci]
                                        * jax[(((g * k.0 + dt) * k.1 + df) * cin_g + ci) * cout_g + co];
                                }
                            }
                        }
                        let ours = raw[(p * fr + q) * c_out + g * cout_g + co];
                        assert!((acc - ours).abs() < 1e-5, "flip adapter at ({p},{q},{g},{co}): jax {acc} vs scatter {ours}");
                    }
                }
            }
        }
    }
}
