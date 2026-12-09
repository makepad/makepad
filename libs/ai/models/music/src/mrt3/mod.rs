//! Magenta RealTime 3 (`mrt3_base`): pure-Rust full-duplex audio-to-audio accompaniment.
//!
//! 48 kHz stereo in, 48 kHz stereo out, one 40 ms codec frame (1920 samples) per step:
//! SpectroStream encoder (8 RVQ tokens) -> Depthformer (encoder, temporal decoder, depth
//! decoder; 12 output tokens) -> SpectroStream decoder -> uniform -6 dB gain -> delay line.
//! Plan: `local/plans/aihub-mrt3.md` (Slice 1).

#![forbid(unsafe_code)]

pub mod conv_stream;
pub mod delay;
pub mod depthformer;
pub mod fft;
pub mod gpu_accel;
pub mod musiccoca;
pub mod ops;
pub mod pipeline;
pub mod spectrostream;
pub mod style;
pub mod weights;

use crate::{DiffusionError, Result};

pub const MRT3_SAMPLE_RATE: u32 = 48_000;
pub const MRT3_CHANNELS: usize = 2;
pub const MRT3_FRAME_RATE_HZ: usize = 25;
pub const MRT3_FRAME_SAMPLES: usize = 1920; // 40 ms @ 48 kHz (4 STFT hops of 480)
pub const MRT3_STFT_WINDOW: usize = 960;
pub const MRT3_STFT_HOP: usize = 480;
pub const MRT3_STFT_BINS: usize = 480; // DC..479 (Nyquist bin 480 dropped)
pub const MRT3_CAUSAL_OFFSET_FRAMES: usize = 8; // 320 ms trained causal lookahead
pub const MRT3_PIPELINE_DELAY_FRAMES: usize = 4; // 160 ms algorithmic (frame+enc+step+dec)
pub const MRT3_NUM_RESERVED_TOKENS: usize = 6;
pub const MRT3_DROPOUT_TOKEN: usize = 6;
pub const MRT3_MULAN_CHANNELS: usize = 12;
pub const MRT3_INPUT_CODEC_CHANNELS: usize = 8;
pub const MRT3_OUTPUT_CODEC_CHANNELS: usize = 12;
pub const MRT3_TOTAL_COND_CHANNELS: usize = 24;
pub const MRT3_MAX_PAST_HORIZON: usize = 50; // 51-frame KV ring
pub const MRT3_OUTPUT_GAIN: f32 = 0.5; // Uniform -6 dB headroom applied to BOTH PCM16 & F32

/// Upstream checkpoint silence tokens for `Mrt3Config::base()` (hard-coded; verified in Slice 2 audit).
pub const SILENT_SPECTROSTREAM_TOKENS: [u16; MRT3_OUTPUT_CODEC_CHANNELS] = [
    681, 886, 404, 457, 991, 119, 1023, 35, 48, 121, 200, 6,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Mrt3Role {
    Bass = 0,
    Drums = 1,
    Other = 2,
    BassDrums = 3,
    BassOther = 4,
    DrumsOther = 5,
    #[default]
    BassDrumsOther = 6,
    Masked = 7, // encodes as raw -1 -> dropout token 6
}

impl Mrt3Role {
    /// Accepts: "bass", "drums", "other", "bass+drums", "bass+other",
    /// "drums+other", "bass+drums+other" / "all" / "full", "masked" / "none".
    /// Stem lists are order-insensitive ("drums+bass" == "bass+drums").
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        match s.as_str() {
            "all" | "full" => return Some(Self::BassDrumsOther),
            "masked" | "none" => return Some(Self::Masked),
            _ => {}
        }
        let (mut bass, mut drums, mut other) = (false, false, false);
        for part in s.split('+') {
            let flag = match part.trim() {
                "bass" => &mut bass,
                "drums" => &mut drums,
                "other" => &mut other,
                _ => return None,
            };
            if *flag {
                return None;
            }
            *flag = true;
        }
        Some(match (bass, drums, other) {
            (true, false, false) => Self::Bass,
            (false, true, false) => Self::Drums,
            (false, false, true) => Self::Other,
            (true, true, false) => Self::BassDrums,
            (true, false, true) => Self::BassOther,
            (false, true, true) => Self::DrumsOther,
            (true, true, true) => Self::BassDrumsOther,
            (false, false, false) => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bass => "bass",
            Self::Drums => "drums",
            Self::Other => "other",
            Self::BassDrums => "bass+drums",
            Self::BassOther => "bass+other",
            Self::DrumsOther => "drums+other",
            Self::BassDrumsOther => "bass+drums+other",
            Self::Masked => "masked",
        }
    }

    /// -1 for Masked, 0..=6 otherwise.
    pub fn raw_token(self) -> i32 {
        match self {
            Self::Masked => -1,
            other => other as i32,
        }
    }
}

/// Verified upstream Mirror guidance (`depthformer.py:212-246`):
/// `w_coarse_gate = (cutoff - rvq_index as f32).clamp(0.0, 1.0)`
/// `w = w_coarse_gate * coarse_style.clamp(-1.5, 1.5) + (1.0 - w_coarse_gate) * fine_style.clamp(-1.5, 1.5)`
/// `guided = (1.0 - w) * lp_prompt + w * lp_live_ref`
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mrt3MirrorConfig {
    pub enabled: bool,
    pub coarse_style: f32, // [-1.5, 1.5], default 0.0
    pub fine_style: f32,   // [-1.5, 1.5], default 0.0
    pub cutoff: f32,       // [0.0, 12.0], default 3.0
}

impl Default for Mrt3MirrorConfig {
    fn default() -> Self {
        Self { enabled: false, coarse_style: 0.0, fine_style: 0.0, cutoff: 3.0 }
    }
}

/// One embedding-producing source inside [`StyleInput::WeightedBlend`].
#[derive(Clone, Debug, PartialEq)]
pub enum StyleBlendSource {
    Text(String),
    AudioRef {
        pcm: std::sync::Arc<[f32]>,
        channels: usize,
        sample_rate_hz: u32,
    },
    Embedding(std::sync::Arc<[f32]>),
}

impl StyleBlendSource {
    fn same_cache_key(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => a == b,
            (
                Self::AudioRef { pcm: pa, channels: ca, sample_rate_hz: sa },
                Self::AudioRef { pcm: pb, channels: cb, sample_rate_hz: sb },
            ) => ca == cb && sa == sb && (std::sync::Arc::ptr_eq(pa, pb) || f32_slice_bits_eq(pa, pb)),
            (Self::Embedding(a), Self::Embedding(b)) => {
                std::sync::Arc::ptr_eq(a, b) || f32_slice_bits_eq(a, b)
            }
            _ => false,
        }
    }
}

/// Weighted source entry for [`StyleInput::WeightedBlend`].
#[derive(Clone, Debug, PartialEq)]
pub struct WeightedStyle {
    pub source: StyleBlendSource,
    pub weight: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum StyleInput {
    Masked,
    Tokens([i32; MRT3_MULAN_CHANNELS]),
    Embedding768(Vec<f32>),
    Preset(String),
    Text(String),
    AudioRef {
        pcm: std::sync::Arc<[f32]>,
        channels: usize,
        sample_rate_hz: u32,
    },
    WeightedBlend(Vec<WeightedStyle>),
}

impl StyleInput {
    /// Fast, NaN-safe cache-key comparison for per-frame style resolution. Uses `Arc::ptr_eq`
    /// first so stable reference audio clips stay O(1) per frame, and compares `f32` bit patterns
    /// so repeated invalid/NaN inputs hit the cached warning instead of re-running every frame.
    pub fn same_cache_key(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Masked, Self::Masked) => true,
            (Self::Tokens(a), Self::Tokens(b)) => a == b,
            (Self::Embedding768(a), Self::Embedding768(b)) => f32_slice_bits_eq(a, b),
            (Self::Preset(a), Self::Preset(b)) => a == b,
            (Self::Text(a), Self::Text(b)) => a == b,
            (
                Self::AudioRef { pcm: pa, channels: ca, sample_rate_hz: sa },
                Self::AudioRef { pcm: pb, channels: cb, sample_rate_hz: sb },
            ) => ca == cb && sa == sb && (std::sync::Arc::ptr_eq(pa, pb) || f32_slice_bits_eq(pa, pb)),
            (Self::WeightedBlend(a), Self::WeightedBlend(b)) => {
                a.len() == b.len()
                    && a.iter().zip(b).all(|(x, y)| {
                        x.weight.to_bits() == y.weight.to_bits()
                            && x.source.same_cache_key(&y.source)
                    })
            }
            _ => false,
        }
    }
}

fn f32_slice_bits_eq(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mrt3Control {
    pub role: Mrt3Role,
    pub style: StyleInput,
    pub cfg_musiccoca: f32, // [-1.0, 4.0], step 0.2, default 1.0
    pub cfg_audio: f32,     // [0.0, 2.0],  step 0.1, default 1.0
    pub cfg_role: f32,      // [-1.0, 4.0], step 0.2, default 1.0
    pub mirror: Mrt3MirrorConfig,
    pub temperature: f32, // [0.0, 4.0],  default 1.0 (<= 1e-6 = greedy argmax)
    pub top_k: usize,     // 0 = disabled (full vocab); 1..=vocab retains top_k; default 30
    pub dad_alpha: f32,   // [0.0, 1.0],  default 0.9
    pub offset_ms: f32,   // [0.0, 320.0], default 0.0
    pub forced_silence: bool,
}

impl Default for Mrt3Control {
    fn default() -> Self {
        Self {
            role: Mrt3Role::default(),
            style: StyleInput::Masked,
            cfg_musiccoca: 1.0,
            cfg_audio: 1.0,
            cfg_role: 1.0,
            mirror: Mrt3MirrorConfig::default(),
            temperature: 1.0,
            top_k: 30,
            dad_alpha: 0.9,
            offset_ms: 0.0,
            forced_silence: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mrt3WeightPrecision {
    F32,
    Bf16,
    Q8_0,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mrt3ExecMode {
    Auto,    // Metal/CUDA keyed GEMM when available, CPU fallback
    CpuOnly, // deterministic pure-Rust f32 reference (tests)
    #[cfg(test)]
    CpuBf16Inputs, // CUDA BF16 GEMMs round their activations before accumulating in F32
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mrt3Config {
    // Conditioning & vocab (all linear cols are multiples of 32 for Q8_0!)
    pub mulan_codebook: usize,       // 1024 (32 in tiny_test)
    pub mulan_embed_dim: usize,      // 768  (32 in tiny_test)
    pub codec_codebook: usize,       // 1024 (32 in tiny_test)
    pub role_codebook: usize,        // 7
    pub cfg_mulan_bins: usize,       // 26 ([-1.0, 4.0] step 0.2)
    pub cfg_audio_bins: usize,       // 21 ([0.0, 2.0] step 0.1)
    pub cfg_role_bins: usize,        // 26 ([-1.0, 4.0] step 0.2)
    pub regular_vocab_padded: usize, // 8448 (512 in tiny_test; rounded up to multiple of 128)
    pub target_vocab_size: usize,    // 6 + 12 * codec_codebook = 12294 (390 in tiny_test)
    // Encoder & Temporal Decoder (XXL_SHALLOW_10)
    pub d_model: usize,          // 3072 (64 in tiny_test)
    pub enc_layers: usize,       // 10   (1 in tiny_test)
    pub temp_layers: usize,      // 10   (1 in tiny_test)
    pub num_heads: usize,        // 24   (2 in tiny_test)
    pub d_head: usize,           // 128  (32 in tiny_test)
    pub ffn_dim: usize,          // 8192 (128 in tiny_test)
    pub max_past_horizon: usize, // 50   (8 in tiny_test)
    pub dad_rate: f32,           // 0.999
    // Depth Decoder (L_SHALLOW_TPU_OPTIMIZED_6)
    pub depth_d_model: usize,     // 1024 (32 in tiny_test)
    pub depth_layers: usize,      // 6    (1 in tiny_test)
    pub depth_num_heads: usize,   // 8    (2 in tiny_test)
    pub depth_d_head: usize,      // 128  (16 in tiny_test)
    pub depth_ffn_dim: usize,     // 4096 (64 in tiny_test)
    pub rope_max_wavelength: f32, // 10000.0
    pub norm_eps: f32,            // 1e-6
    pub logit_soft_cap: f32,      // 30.0
    // SpectroStream 48 kHz Stereo (STFT window/hop/bins are fixed constants coupled to Fft960)
    pub enc_base_depth: usize,              // 32   (2 in tiny_test)
    pub dec_base_depth: usize,              // 64   (4 in tiny_test)
    pub conv_kernel: (usize, usize),        // (7, 7) ((3, 3) in tiny_test)
    pub stage_ratios: [(usize, usize); 7],  // [(1,2),(1,2),(1,3),(1,2),(1,2),(2,2),(2,1)]
    pub stage_mults: [usize; 7],            // [2,1,2,1,1,2,1]
    pub channel_splits: usize,              // 2
    pub channel_recombo_block: usize, // 6 (-2 % 8: encoder_0..5 grouped=2, encoder_6+bottleneck grouped=1)
    pub rvq_codebooks: usize,         // 64   (12 in tiny_test)
    pub rvq_dim: usize,               // 256  (16 in tiny_test)
    pub decoder_lookahead_frames: usize, // 1 (Lookahead(4) STFT steps before InverseSTFT)
}

const STAGE_RATIOS: [(usize, usize); 7] = [(1, 2), (1, 2), (1, 3), (1, 2), (1, 2), (2, 2), (2, 1)];
const STAGE_MULTS: [usize; 7] = [2, 1, 2, 1, 1, 2, 1];

impl Mrt3Config {
    pub fn base() -> Self {
        Self {
            mulan_codebook: 1024,
            mulan_embed_dim: 768,
            codec_codebook: 1024,
            role_codebook: 7,
            cfg_mulan_bins: 26,
            cfg_audio_bins: 21,
            cfg_role_bins: 26,
            regular_vocab_padded: 8448,
            target_vocab_size: 6 + 12 * 1024,
            d_model: 3072,
            enc_layers: 10,
            temp_layers: 10,
            num_heads: 24,
            d_head: 128,
            ffn_dim: 8192,
            max_past_horizon: MRT3_MAX_PAST_HORIZON,
            dad_rate: 0.999,
            depth_d_model: 1024,
            depth_layers: 6,
            depth_num_heads: 8,
            depth_d_head: 128,
            depth_ffn_dim: 4096,
            rope_max_wavelength: 10_000.0,
            norm_eps: 1e-6,
            logit_soft_cap: 30.0,
            enc_base_depth: 32,
            dec_base_depth: 64,
            conv_kernel: (7, 7),
            stage_ratios: STAGE_RATIOS,
            stage_mults: STAGE_MULTS,
            channel_splits: 2,
            channel_recombo_block: 6,
            rvq_codebooks: 64,
            rvq_dim: 256,
            decoder_lookahead_frames: 1,
        }
    }

    /// All linear input widths are multiples of 32 so Q8_0 tests work cleanly.
    pub fn tiny_test() -> Self {
        Self {
            mulan_codebook: 32,
            mulan_embed_dim: 32,
            codec_codebook: 32,
            regular_vocab_padded: 512,
            target_vocab_size: 6 + 12 * 32,
            d_model: 64,
            enc_layers: 1,
            temp_layers: 1,
            num_heads: 2,
            d_head: 32,
            ffn_dim: 128,
            max_past_horizon: 8,
            depth_d_model: 32,
            depth_layers: 1,
            depth_num_heads: 2,
            depth_d_head: 16,
            depth_ffn_dim: 64,
            enc_base_depth: 2,
            dec_base_depth: 4,
            conv_kernel: (3, 3),
            rvq_codebooks: 12,
            rvq_dim: 16,
            ..Self::base()
        }
    }

    pub fn is_base_checkpoint(&self) -> bool {
        *self == Self::base()
    }

    /// Row offsets of the 12 regular-embedder channels: 8 codec channels (`7 + codec_codebook`
    /// rows each), role (`7 + role_codebook`), then the three CFG channels (`6 + bins` each).
    pub fn regular_channel_offsets(&self) -> [usize; 12] {
        let mut offsets = [0usize; 12];
        let codec = 7 + self.codec_codebook;
        for (c, offset) in offsets.iter_mut().enumerate().take(MRT3_INPUT_CODEC_CHANNELS) {
            *offset = c * codec;
        }
        offsets[8] = MRT3_INPUT_CODEC_CHANNELS * codec;
        offsets[9] = offsets[8] + 7 + self.role_codebook;
        offsets[10] = offsets[9] + 6 + self.cfg_mulan_bins;
        offsets[11] = offsets[10] + 6 + self.cfg_audio_bins;
        offsets
    }

    pub fn regular_vocab_unpadded(&self) -> usize {
        self.regular_channel_offsets()[11] + 6 + self.cfg_role_bins
    }

    /// Rows of the MuLan dequantizer table: 12 channels of `7 + mulan_codebook` rows.
    pub fn mulan_rows(&self) -> usize {
        MRT3_MULAN_CHANNELS * (7 + self.mulan_codebook)
    }

    pub fn validate(&self) -> Result<()> {
        let fail = |what: &str| Err(DiffusionError::model(format!("mrt3 config: {what}")));
        if self.num_heads * self.d_head != self.d_model || self.d_head % 2 != 0 {
            return fail("d_model must equal num_heads * d_head with an even d_head");
        }
        if self.depth_num_heads * self.depth_d_head != self.depth_d_model || self.depth_d_head % 2 != 0 {
            return fail("depth_d_model must equal depth_num_heads * depth_d_head with an even head");
        }
        let linear_cols = [
            self.mulan_embed_dim,
            self.d_model,
            self.ffn_dim,
            self.depth_d_model,
            self.depth_ffn_dim,
        ];
        if linear_cols.iter().any(|&c| c == 0 || c % 32 != 0) {
            return fail("every linear input width must be a nonzero multiple of 32 (Q8_0 blocks)");
        }
        if self.codec_codebook == 0 || self.codec_codebook > u16::MAX as usize + 1 {
            return fail("codec_codebook must fit u16 tokens");
        }
        if self.mulan_codebook == 0 || self.role_codebook != 7 {
            return fail("mulan_codebook must be nonzero and role_codebook 7");
        }
        if (self.cfg_mulan_bins, self.cfg_audio_bins, self.cfg_role_bins) != (26, 21, 26) {
            return fail("CFG bins are fixed at 26 / 21 / 26");
        }
        if self.target_vocab_size != MRT3_NUM_RESERVED_TOKENS + 12 * self.codec_codebook {
            return fail("target_vocab_size must be 6 + 12 * codec_codebook");
        }
        let unpadded = self.regular_vocab_unpadded();
        if self.regular_vocab_padded < unpadded || self.regular_vocab_padded % 128 != 0 {
            return fail("regular_vocab_padded must cover the 12 channels, rounded to 128");
        }
        if self.enc_layers == 0 || self.temp_layers == 0 || self.depth_layers == 0 {
            return fail("every transformer stack needs at least one layer");
        }
        if self.max_past_horizon == 0 || !(self.dad_rate > 0.0 && self.dad_rate <= 1.0) {
            return fail("max_past_horizon must be >= 1 and dad_rate in (0, 1]");
        }
        if !(self.norm_eps > 0.0 && self.logit_soft_cap > 0.0 && self.rope_max_wavelength > 1.0) {
            return fail("norm_eps, logit_soft_cap and rope_max_wavelength must be positive");
        }
        if self.channel_splits != MRT3_CHANNELS
            || self.channel_recombo_block == 0
            || self.channel_recombo_block > 6
        {
            return fail("channel_splits must be 2 (stereo) and channel_recombo_block in 1..=6");
        }
        if self.enc_base_depth == 0 || self.dec_base_depth == 0 || self.stage_mults.contains(&0) {
            return fail("SpectroStream depths and stage multipliers must be nonzero");
        }
        if self.conv_kernel.0 == 0 || self.conv_kernel.1 == 0 {
            return fail("conv_kernel must be nonzero");
        }
        let (mut t, mut f) = (MRT3_FRAME_SAMPLES / MRT3_STFT_HOP, MRT3_STFT_BINS);
        for &(st, sf) in &self.stage_ratios {
            if st == 0 || sf == 0 || t % st != 0 || f % sf != 0 {
                return fail("stage_ratios must divide the 4 x 480 STFT frame exactly");
            }
            t /= st;
            f /= sf;
        }
        if t != 1 {
            return fail("stage_ratios must reduce the 4 STFT steps of a frame to 1 latent");
        }
        if self.rvq_codebooks < MRT3_OUTPUT_CODEC_CHANNELS || self.rvq_dim == 0 {
            return fail("rvq_codebooks must be >= 12 and rvq_dim nonzero");
        }
        if self.decoder_lookahead_frames != 1 {
            return fail("decoder_lookahead_frames is fixed at 1 (Lookahead(4))");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Mrt3FrameTimings {
    pub encode_ms: f64,
    pub depthformer_ms: f64,
    pub decode_ms: f64,
    pub total_ms: f64,
}

#[derive(Clone, Debug)]
pub struct Mrt3StepOutput {
    /// Interleaved stereo f32 samples (`len == 1920 * 2`), scaled by `MRT3_OUTPUT_GAIN` (0.5)
    /// and passed through `CausalDelayLine`.
    pub pcm_stereo: std::sync::Arc<[f32]>,
    pub output_tokens: [u16; MRT3_OUTPUT_CODEC_CHANNELS],
    pub input_tokens: [i32; MRT3_INPUT_CODEC_CHANNELS],
    pub style_tokens: [i32; MRT3_MULAN_CHANNELS],
    pub style_warning: Option<String>,
    pub encoder_primed: bool,
    pub decoder_primed: bool,
    pub timings: Mrt3FrameTimings,
    pub frame_index: u64,
}
