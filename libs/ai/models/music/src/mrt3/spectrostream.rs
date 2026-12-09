//! SpectroStream 48 kHz stereo codec (upstream `spectrostream/modeling.py`, 8 blocks):
//! `reverse_causal` STFT -> grouped conv encoder (stereo split until `channel_recombo_block`)
//! -> 1280-d flatten -> 256-d latent -> RVQ (8 of 64 levels in, 12 out) -> decoder mirror ->
//! `Lookahead(4)` -> `causal` iSTFT. Activations are `[T, F, C]`, channels fastest.

use super::conv_stream::{avg_pool_2d, elu_inplace, upsample_nearest_2d, Conv2dWeights, StreamingConv2d, StreamingConvTranspose2d};
use super::fft::{StreamingIstft, StreamingStft, FRAME_SPEC_FLOATS};
use super::{Mrt3Config, MRT3_FRAME_SAMPLES, MRT3_INPUT_CODEC_CHANNELS, MRT3_OUTPUT_CODEC_CHANNELS, MRT3_STFT_BINS, MRT3_STFT_HOP};
use crate::{DiffusionError, Result};
use std::sync::Arc;

/// One residual stage: total channels in/out (grouped layers keep groups contiguous).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageSpec {
    pub c_in: usize,
    pub c_out: usize,
    pub stride: (usize, usize),
    pub kernel: (usize, usize),
    pub groups: usize,
    pub t_in: usize,
    pub freq_in: usize,
    pub freq_out: usize,
}

/// `d[0] = base`, `d[i + 1] = d[i] * mults[i]` (per-group depths).
fn depths(base: usize, mults: &[usize; 7]) -> [usize; 8] {
    let mut d = [base; 8];
    for i in 0..7 {
        d[i + 1] = d[i] * mults[i];
    }
    d
}

fn stage_kernel((s_t, s_f): (usize, usize)) -> (usize, usize) {
    ((2 * s_t).max(3), (2 * s_f).max(3))
}

/// `encoder_0..6`: grouped (=2) before `channel_recombo_block`, whose input is the concatenated
/// stereo groups; ungrouped from there on.
pub fn encoder_stages(cfg: &Mrt3Config) -> [StageSpec; 7] {
    let d = depths(cfg.enc_base_depth, &cfg.stage_mults);
    let rb = cfg.channel_recombo_block;
    let (mut t, mut f) = (MRT3_FRAME_SAMPLES / MRT3_STFT_HOP, MRT3_STFT_BINS);
    std::array::from_fn(|i| {
        let stride = cfg.stage_ratios[i];
        let groups = if i < rb { cfg.channel_splits } else { 1 };
        let c_in = if i <= rb { cfg.channel_splits * d[i] } else { d[i] };
        let spec = StageSpec { c_in, c_out: groups * d[i + 1], stride, kernel: stage_kernel(stride), groups, t_in: t, freq_in: f, freq_out: f / stride.1 };
        t /= stride.0;
        f /= stride.1;
        spec
    })
}

/// `decoder_0..6`, mirroring `encoder_6..0`; the stereo split follows the recombo stage.
pub fn decoder_stages(cfg: &Mrt3Config) -> [StageSpec; 7] {
    let e = depths(cfg.dec_base_depth, &cfg.stage_mults);
    let enc = encoder_stages(cfg);
    let rb = cfg.channel_recombo_block;
    let mut t = 1;
    std::array::from_fn(|k| {
        let i = 6 - k;
        let stride = cfg.stage_ratios[i];
        let groups = if i >= rb { 1 } else { cfg.channel_splits };
        let c_in = if i >= rb { e[i + 1] } else { cfg.channel_splits * e[i + 1] };
        let c_out = if i > rb { e[i] } else { cfg.channel_splits * e[i] };
        let spec = StageSpec { c_in, c_out, stride, kernel: stage_kernel(stride), groups, t_in: t, freq_in: enc[i].freq_out, freq_out: enc[i].freq_in };
        t *= stride.0;
        spec
    })
}

/// Frequency bins of the latent grid (5 for the upstream ratios).
pub fn latent_freq_bins(cfg: &Mrt3Config) -> usize {
    encoder_stages(cfg)[6].freq_out
}

/// Flattened encoder width (`5 * 256 = 1280` for `base()`).
pub fn encoder_flat_dim(cfg: &Mrt3Config) -> usize {
    latent_freq_bins(cfg) * encoder_stages(cfg)[6].c_out
}

/// Decoder grid channels (`512` for `base()`) and flattened width (`2560`).
pub fn decoder_grid_channels(cfg: &Mrt3Config) -> usize {
    decoder_stages(cfg)[0].c_in
}

pub struct EncoderUnitWeights {
    pub conv_3x3: Arc<Conv2dWeights>,
    pub conv_a: Arc<Conv2dWeights>,
    pub shortcut: Option<Arc<Conv2dWeights>>,
}

pub struct SpectroEncoderWeights {
    pub base_conv_first: Arc<Conv2dWeights>,
    pub stages: Vec<EncoderUnitWeights>,
    pub bottleneck: EncoderUnitWeights,
    pub out_last: Arc<Conv2dWeights>,
    pub out_b1: Arc<Conv2dWeights>,
    pub out_b2: Arc<Conv2dWeights>,
}

pub struct DecoderUnitWeights {
    pub conv_t: Arc<Conv2dWeights>,
    pub conv_3x3: Arc<Conv2dWeights>,
    pub shortcut: Option<Arc<Conv2dWeights>>,
}

pub struct SpectroDecoderWeights {
    pub in_first: Arc<Conv2dWeights>,
    pub in_b1: Arc<Conv2dWeights>,
    pub in_b2: Arc<Conv2dWeights>,
    pub in_res_a: Arc<Conv2dWeights>,
    pub in_res_b: Arc<Conv2dWeights>,
    pub stages: Vec<DecoderUnitWeights>,
    pub base_conv_last: Arc<Conv2dWeights>,
}

/// Residual vector quantizer codebooks `[num_quantizers, codebook_size, dim]`.
pub struct RvqCodebooks {
    pub num_quantizers: usize,
    pub codebook_size: usize,
    pub dim: usize,
    pub codebooks: Vec<f32>,
    pub norms_sq: Vec<f32>,
}

impl RvqCodebooks {
    pub fn new(num_quantizers: usize, codebook_size: usize, dim: usize, codebooks: Vec<f32>) -> Result<Self> {
        if codebooks.len() != num_quantizers * codebook_size * dim || codebook_size == 0 || dim == 0 {
            return Err(DiffusionError::model("mrt3 rvq: codebook shape mismatch"));
        }
        let norms_sq = codebooks.chunks_exact(dim).map(|c| super::ops::dot(c, c)).collect();
        Ok(Self { num_quantizers, codebook_size, dim, codebooks, norms_sq })
    }

    fn entry(&self, q: usize, c: usize) -> &[f32] {
        &self.codebooks[(q * self.codebook_size + c) * self.dim..][..self.dim]
    }

    /// Greedy residual quantization over the first `out.len()` levels (lowest index on ties).
    pub fn encode(&self, x: &[f32], out: &mut [u16]) {
        let mut res = x.to_vec();
        for (q, tok) in out.iter_mut().enumerate() {
            let mut best = (f32::INFINITY, 0);
            for c in 0..self.codebook_size {
                let d = self.norms_sq[q * self.codebook_size + c] - 2.0 * super::ops::dot(&res, self.entry(q, c));
                if d < best.0 {
                    best = (d, c);
                }
            }
            *tok = best.1 as u16;
            for (r, e) in res.iter_mut().zip(self.entry(q, best.1)) {
                *r -= e;
            }
        }
    }

    /// `Σ_q codebook[q][tokens[q]]`.
    pub fn decode(&self, tokens: &[u16], out: &mut [f32]) {
        out.fill(0.0);
        for (q, &t) in tokens.iter().enumerate() {
            let c = (t as usize).min(self.codebook_size - 1);
            for (o, e) in out.iter_mut().zip(self.entry(q, c)) {
                *o += e;
            }
        }
    }
}

fn conv(w: &Arc<Conv2dWeights>, stride: (usize, usize), freq_in: usize) -> Result<StreamingConv2d> {
    StreamingConv2d::new_shared(w.clone(), stride, freq_in)
}

fn add_into(dst: &mut [f32], src: &[f32]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d += s;
    }
}

/// Encoder residual unit: `main = ELU -> conv3x3 -> ELU -> conv_a(stride)`,
/// `shortcut = [AvgPool(stride)] -> [conv1x1 if c_in != c_out]`.
struct EncUnit {
    conv_3x3: StreamingConv2d,
    conv_a: StreamingConv2d,
    shortcut: Option<StreamingConv2d>,
    spec: StageSpec,
}

impl EncUnit {
    fn new(w: &EncoderUnitWeights, spec: StageSpec) -> Result<Self> {
        Ok(Self {
            conv_3x3: conv(&w.conv_3x3, (1, 1), spec.freq_in)?,
            conv_a: conv(&w.conv_a, spec.stride, spec.freq_in)?,
            shortcut: w.shortcut.as_ref().map(|s| conv(s, (1, 1), spec.freq_out)).transpose()?,
            spec,
        })
    }

    fn reset(&mut self) {
        self.conv_3x3.reset();
        self.conv_a.reset();
        if let Some(s) = &mut self.shortcut {
            s.reset();
        }
    }

    fn forward(&mut self, x: &[f32]) -> Result<Vec<f32>> {
        let s = self.spec;
        let (mut h, mut out) = (x.to_vec(), Vec::new());
        elu_inplace(&mut h);
        self.conv_3x3.forward_chunk(&h, s.t_in, &mut out)?;
        elu_inplace(&mut out);
        self.conv_a.forward_chunk(&out, s.t_in, &mut h)?;
        let mut short = if s.stride != (1, 1) {
            let mut p = Vec::new();
            avg_pool_2d(x, s.t_in, s.freq_in, s.c_in, s.stride, &mut p);
            p
        } else {
            x.to_vec()
        };
        if let Some(c) = &mut self.shortcut {
            c.forward_chunk(&short, s.t_in / s.stride.0, &mut out)?;
            short = std::mem::take(&mut out);
        }
        if short.len() != h.len() {
            return Err(DiffusionError::model("mrt3 encoder unit: shortcut shape mismatch"));
        }
        add_into(&mut h, &short);
        Ok(h)
    }
}

pub struct SpectroStreamEncoder {
    stft: StreamingStft,
    spec: Vec<f32>,
    base_conv_first: StreamingConv2d,
    stages: Vec<EncUnit>,
    bottleneck: EncUnit,
    out_last: StreamingConv2d,
    out_b1: StreamingConv2d,
    out_b2: StreamingConv2d,
    rvq_dim: usize,
}

impl SpectroStreamEncoder {
    pub fn new(cfg: &Mrt3Config, weights: &SpectroEncoderWeights) -> Result<Self> {
        cfg.validate()?;
        let specs = encoder_stages(cfg);
        if weights.stages.len() != specs.len() {
            return Err(DiffusionError::model("mrt3 encoder: stage count mismatch"));
        }
        let stages = weights.stages.iter().zip(specs).map(|(w, s)| EncUnit::new(w, s)).collect::<Result<Vec<_>>>()?;
        let last = specs[6];
        let bspec = StageSpec { c_in: last.c_out, stride: (1, 1), kernel: (3, 3), groups: 1, t_in: 1, freq_in: last.freq_out, ..last };
        Ok(Self {
            stft: StreamingStft::new(),
            spec: vec![0.0; FRAME_SPEC_FLOATS],
            base_conv_first: conv(&weights.base_conv_first, (1, 1), MRT3_STFT_BINS)?,
            stages,
            bottleneck: EncUnit::new(&weights.bottleneck, bspec)?,
            out_last: conv(&weights.out_last, (1, 1), 1)?,
            out_b1: conv(&weights.out_b1, (1, 1), 1)?,
            out_b2: conv(&weights.out_b2, (1, 1), 1)?,
            rvq_dim: cfg.rvq_dim,
        })
    }

    pub fn reset(&mut self) {
        self.stft.reset();
        self.base_conv_first.reset();
        self.stages.iter_mut().for_each(EncUnit::reset);
        self.bottleneck.reset();
        self.out_last.reset();
        self.out_b1.reset();
        self.out_b2.reset();
    }

    /// The 4 STFT steps of one codec frame -> its latent vector.
    fn run_stack(&mut self) -> Result<Vec<f32>> {
        let mut x = Vec::new();
        self.base_conv_first.forward_chunk(&self.spec, MRT3_FRAME_SAMPLES / MRT3_STFT_HOP, &mut x)?;
        for stage in &mut self.stages {
            x = stage.forward(&x)?;
        }
        x = self.bottleneck.forward(&x)?;
        // Flatten [1, F, C] -> [1, 1, F*C] (same memory), then
        // conv1x1_last(x) + conv1x1_b2(ELU(conv1x1_b1(ELU(x)))).
        let (mut a, mut b, mut c) = (Vec::new(), Vec::new(), x.clone());
        self.out_last.forward_chunk(&x, 1, &mut a)?;
        elu_inplace(&mut c);
        self.out_b1.forward_chunk(&c, 1, &mut b)?;
        elu_inplace(&mut b);
        self.out_b2.forward_chunk(&b, 1, &mut c)?;
        add_into(&mut a, &c);
        if a.len() != self.rvq_dim {
            return Err(DiffusionError::model("mrt3 encoder: latent width mismatch"));
        }
        Ok(a)
    }

    pub(crate) fn push_stft(&mut self, stereo_1920: &[f32]) -> Result<Option<&[f32]>> {
        if stereo_1920.len() != MRT3_FRAME_SAMPLES * 2 {
            return Err(DiffusionError::model(format!("mrt3 encoder: frame of {} floats, expected 3840", stereo_1920.len())));
        }
        if !self.stft.push_frame(stereo_1920, &mut self.spec) {
            return Ok(None);
        }
        Ok(Some(&self.spec))
    }

    pub(crate) fn flush_stft(&mut self) -> Option<&[f32]> {
        self.stft.flush_frame(&mut self.spec).then_some(self.spec.as_slice())
    }

    pub(crate) fn quantize_8(latent: &[f32], rvq: &RvqCodebooks) -> [u16; MRT3_INPUT_CODEC_CHANNELS] {
        let mut t = [0u16; MRT3_INPUT_CODEC_CHANNELS];
        rvq.encode(latent, &mut t);
        t
    }

    fn encode_latent(&mut self, stereo_1920: &[f32]) -> Result<Option<Vec<f32>>> {
        if self.push_stft(stereo_1920)?.is_none() {
            return Ok(None);
        }
        self.run_stack().map(Some)
    }

    /// Encodes 1920 interleaved stereo samples -> `Ok(None)` on priming frame 0,
    /// `Ok(Some([u16; 8]))` on frames `>= 1`.
    pub fn encode_frame(&mut self, stereo_1920: &[f32], rvq: &RvqCodebooks) -> Result<Option<[u16; MRT3_INPUT_CODEC_CHANNELS]>> {
        Ok(self.encode_latent(stereo_1920)?.map(|l| Self::quantize_8(&l, rvq)))
    }

    /// Offline flush of the final buffered frame (zero lookahead past EOF).
    pub fn flush_frame(&mut self, rvq: &RvqCodebooks) -> Result<Option<[u16; MRT3_INPUT_CODEC_CHANNELS]>> {
        if !self.stft.flush_frame(&mut self.spec) {
            return Ok(None);
        }
        Ok(Some(Self::quantize_8(&self.run_stack()?, rvq)))
    }

    /// Encodes 2 silent frames and quantizes all 12 RVQ levels (used for synthetic `tiny_test()` configs).
    pub fn compute_silent_tokens_12(&mut self, rvq: &RvqCodebooks) -> Result<[u16; MRT3_OUTPUT_CODEC_CHANNELS]> {
        self.reset();
        let silence = vec![0.0f32; MRT3_FRAME_SAMPLES * 2];
        self.encode_latent(&silence)?;
        let latent = self.encode_latent(&silence)?.ok_or_else(|| DiffusionError::model("mrt3 encoder: silence did not prime"))?;
        self.reset();
        let mut t = [0u16; MRT3_OUTPUT_CODEC_CHANNELS];
        rvq.encode(&latent, &mut t);
        Ok(t)
    }
}

/// Decoder residual unit: `main = ELU -> convT(stride) -> ELU -> conv3x3`,
/// `shortcut = [conv1x1 if c_in != c_out] -> [Upsample(stride)]`.
struct DecUnit {
    conv_t: StreamingConvTranspose2d,
    conv_3x3: StreamingConv2d,
    shortcut: Option<StreamingConv2d>,
    spec: StageSpec,
}

impl DecUnit {
    fn new(w: &DecoderUnitWeights, spec: StageSpec) -> Result<Self> {
        Ok(Self {
            conv_t: StreamingConvTranspose2d::new_shared(w.conv_t.clone(), spec.stride, spec.freq_in, spec.freq_out)?,
            conv_3x3: conv(&w.conv_3x3, (1, 1), spec.freq_out)?,
            shortcut: w.shortcut.as_ref().map(|s| conv(s, (1, 1), spec.freq_in)).transpose()?,
            spec,
        })
    }

    fn reset(&mut self) {
        self.conv_t.reset();
        self.conv_3x3.reset();
        if let Some(s) = &mut self.shortcut {
            s.reset();
        }
    }

    fn forward(&mut self, x: &[f32]) -> Result<Vec<f32>> {
        let s = self.spec;
        let t_out = s.t_in * s.stride.0;
        let (mut h, mut out) = (x.to_vec(), Vec::new());
        elu_inplace(&mut h);
        self.conv_t.forward_chunk(&h, s.t_in, &mut out)?;
        elu_inplace(&mut out);
        self.conv_3x3.forward_chunk(&out, t_out, &mut h)?;
        let (short_in, c_short) = match &mut self.shortcut {
            Some(c) => {
                c.forward_chunk(x, s.t_in, &mut out)?;
                (std::mem::take(&mut out), s.c_out)
            }
            None => (x.to_vec(), s.c_in),
        };
        let short = if s.stride != (1, 1) {
            let mut u = Vec::new();
            upsample_nearest_2d(&short_in, s.t_in, s.freq_in, c_short, s.stride, &mut u);
            u
        } else {
            short_in
        };
        if short.len() != h.len() {
            return Err(DiffusionError::model("mrt3 decoder unit: shortcut shape mismatch"));
        }
        add_into(&mut h, &short);
        Ok(h)
    }
}

pub struct SpectroStreamDecoder {
    in_first: StreamingConv2d,
    in_b1: StreamingConv2d,
    in_b2: StreamingConv2d,
    in_res_a: StreamingConv2d,
    in_res_b: StreamingConv2d,
    stages: Vec<DecUnit>,
    base_conv_last: StreamingConv2d,
    lookahead_primed: bool,
    istft: StreamingIstft,
    rvq_dim: usize,
    latent_freq: usize,
}

impl SpectroStreamDecoder {
    pub fn new(cfg: &Mrt3Config, weights: &SpectroDecoderWeights) -> Result<Self> {
        cfg.validate()?;
        let specs = decoder_stages(cfg);
        if weights.stages.len() != specs.len() {
            return Err(DiffusionError::model("mrt3 decoder: stage count mismatch"));
        }
        let latent_freq = latent_freq_bins(cfg);
        Ok(Self {
            in_first: conv(&weights.in_first, (1, 1), 1)?,
            in_b1: conv(&weights.in_b1, (1, 1), 1)?,
            in_b2: conv(&weights.in_b2, (1, 1), 1)?,
            in_res_a: conv(&weights.in_res_a, (1, 1), latent_freq)?,
            in_res_b: conv(&weights.in_res_b, (1, 1), latent_freq)?,
            stages: weights.stages.iter().zip(specs).map(|(w, s)| DecUnit::new(w, s)).collect::<Result<Vec<_>>>()?,
            base_conv_last: conv(&weights.base_conv_last, (1, 1), MRT3_STFT_BINS)?,
            lookahead_primed: false,
            istft: StreamingIstft::new(),
            rvq_dim: cfg.rvq_dim,
            latent_freq,
        })
    }

    pub fn reset(&mut self) {
        for c in [&mut self.in_first, &mut self.in_b1, &mut self.in_b2, &mut self.in_res_a, &mut self.in_res_b, &mut self.base_conv_last] {
            c.reset();
        }
        self.stages.iter_mut().for_each(DecUnit::reset);
        self.lookahead_primed = false;
        self.istft.reset();
    }

    /// Decodes 12 RVQ tokens -> 1920 interleaved stereo f32 samples (unscaled raw decoder output).
    /// Incorporates `Lookahead(4)` (`decoder_lookahead = 1`): frame 0 discards the initial 4 pre-lookahead
    /// STFT steps and writes silence (returns `primed = false`); frames `>= 1` emit audio (returns `primed = true`).
    pub fn decode_frame(&mut self, tokens: &[u16; MRT3_OUTPUT_CODEC_CHANNELS], rvq: &RvqCodebooks, out_stereo_1920: &mut [f32]) -> Result<bool> {
        if out_stereo_1920.len() != MRT3_FRAME_SAMPLES * 2 {
            return Err(DiffusionError::model("mrt3 decoder: output frame must hold 3840 floats"));
        }
        let mut latent = vec![0.0f32; self.rvq_dim];
        rvq.decode(tokens, &mut latent);
        // input_layer: conv1x1_first(x) + conv1x1_b2(ELU(conv1x1_b1(x))), reshaped [1, F, C].
        let (mut a, mut b, mut c) = (Vec::new(), Vec::new(), Vec::new());
        self.in_first.forward_chunk(&latent, 1, &mut a)?;
        self.in_b1.forward_chunk(&latent, 1, &mut b)?;
        elu_inplace(&mut b);
        self.in_b2.forward_chunk(&b, 1, &mut c)?;
        add_into(&mut a, &c);
        if a.len() % self.latent_freq != 0 {
            return Err(DiffusionError::model("mrt3 decoder: input layer width mismatch"));
        }
        // input_layers_residual_unit: x + conv3x3(ELU(conv3x3_a(ELU(x)))).
        let mut h = a.clone();
        elu_inplace(&mut h);
        self.in_res_a.forward_chunk(&h, 1, &mut b)?;
        elu_inplace(&mut b);
        self.in_res_b.forward_chunk(&b, 1, &mut c)?;
        add_into(&mut a, &c);
        let mut x = a;
        for stage in &mut self.stages {
            x = stage.forward(&x)?;
        }
        elu_inplace(&mut x);
        let mut spec = Vec::new();
        self.base_conv_last.forward_chunk(&x, MRT3_FRAME_SAMPLES / MRT3_STFT_HOP, &mut spec)?;
        self.finish_istft(&spec, out_stereo_1920)
    }

    /// Applies `Lookahead(4)` priming and `StreamingIstft` to a decoded `[4, 480, 4]` spectrum.
    pub(crate) fn finish_istft(&mut self, spec: &[f32], out_stereo_1920: &mut [f32]) -> Result<bool> {
        if out_stereo_1920.len() != MRT3_FRAME_SAMPLES * 2 {
            return Err(DiffusionError::model("mrt3 decoder: output frame must hold 3840 floats"));
        }
        if spec.len() != FRAME_SPEC_FLOATS {
            return Err(DiffusionError::model("mrt3 decoder: output layer shape mismatch"));
        }
        if !self.lookahead_primed {
            self.lookahead_primed = true;
            out_stereo_1920.fill(0.0);
            return Ok(false);
        }
        self.istft.push_frame(spec, out_stereo_1920);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mrt3::weights::Mrt3Weights;
    use crate::mrt3::Mrt3WeightPrecision;

    #[test]
    fn spectrostream_streaming_encode_decode_priming_lookahead_and_reset() {
        let cfg = Mrt3Config::tiny_test();
        let base = Mrt3Config::base();
        let (enc_specs, dec_specs) = (encoder_stages(&base), decoder_stages(&base));
        assert_eq!((enc_specs[0].c_in, enc_specs[0].c_out, enc_specs[0].kernel), (64, 128, (3, 4)), "encoder_0 32->64 per group");
        assert_eq!((enc_specs[6].c_in, enc_specs[6].c_out, enc_specs[6].groups, enc_specs[6].kernel), (512, 256, 1, (4, 3)), "recombo encoder_6");
        assert_eq!((encoder_flat_dim(&base), decoder_grid_channels(&base) * latent_freq_bins(&base)), (1280, 2560), "flatten widths");
        assert_eq!((dec_specs[0].c_in, dec_specs[0].c_out, dec_specs[0].groups), (512, 1024, 1), "decoder_0 ungrouped");
        assert_eq!((dec_specs[4].c_in, dec_specs[4].c_out, dec_specs[4].kernel, dec_specs[6].freq_out), (512, 256, (3, 6), MRT3_STFT_BINS), "decoder_4 / decoder_6");

        let weights = Mrt3Weights::synthetic_for_test(&cfg, Mrt3WeightPrecision::F32, 9).unwrap();
        let mut enc = SpectroStreamEncoder::new(&cfg, &weights.spectro_enc).unwrap();
        let mut dec = SpectroStreamDecoder::new(&cfg, &weights.spectro_dec).unwrap();
        const FRAMES: usize = 7;
        let input: Vec<f32> = (0..FRAMES * 3840)
            .map(|i| {
                let t = (i / 2) as f32 / 48_000.0;
                0.5 * (2.0 * std::f32::consts::PI * if i % 2 == 0 { 220.0 } else { 330.0 } * t).sin()
            })
            .collect();
        let run = |enc: &mut SpectroStreamEncoder, dec: &mut SpectroStreamDecoder| {
            let (mut tokens, mut audio) = (Vec::new(), Vec::new());
            for m in 0..FRAMES {
                let got = enc.encode_frame(&input[m * 3840..(m + 1) * 3840], &weights.rvq).unwrap();
                assert_eq!(got.is_some(), m > 0, "frame {m}: encoder priming");
                if let Some(t) = got {
                    assert!(t.iter().all(|&v| (v as usize) < cfg.codec_codebook), "frame {m}: tokens {t:?} in 0..32");
                    tokens.push(t);
                }
                let mut out_tokens = [0u16; MRT3_OUTPUT_CODEC_CHANNELS];
                for (q, v) in out_tokens.iter_mut().enumerate() {
                    *v = ((m * 7 + q * 3) % cfg.codec_codebook) as u16;
                }
                let mut pcm = vec![1.0f32; 3840];
                let primed = dec.decode_frame(&out_tokens, &weights.rvq, &mut pcm).unwrap();
                assert_eq!(primed, m > 0, "frame {m}: decoder Lookahead(4) priming");
                if m == 0 {
                    assert!(pcm.iter().all(|&v| v == 0.0), "frame 0 decodes silence");
                } else {
                    assert!(pcm.iter().all(|v| v.is_finite()), "frame {m}: finite audio");
                    assert!(pcm.iter().any(|&v| v != 0.0), "frame {m}: audio is not silence");
                }
                audio.push(pcm);
            }
            let flushed = enc.flush_frame(&weights.rvq).unwrap();
            assert!(flushed.is_some(), "flush emits the last buffered frame");
            tokens.push(flushed.unwrap());
            (tokens, audio)
        };
        let first = run(&mut enc, &mut dec);
        enc.reset();
        dec.reset();
        let replay = run(&mut enc, &mut dec);
        assert_eq!(first.0, replay.0, "reset replays bit-identical tokens");
        assert_eq!(first.1, replay.1, "reset replays bit-identical audio");
        let silent = enc.compute_silent_tokens_12(&weights.rvq).unwrap();
        assert_eq!(silent, enc.compute_silent_tokens_12(&weights.rvq).unwrap(), "silence tokens are stable");
    }
}
