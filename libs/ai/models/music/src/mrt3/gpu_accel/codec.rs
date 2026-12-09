#![forbid(unsafe_code)]

//! Compiled Metal graphs for SpectroStream's streaming 2D convolution encoder and decoder.
//!
//! Activations travel in ggml 4D layout `[F, T, C_g, G]` (`ne0 = freq`, `ne1 = time`,
//! `ne2 = channels per group`, `ne3 = stereo groups`). Every forward `StreamingConv2d` runs as
//! `im2col + mul_mat` (1×1 convs as direct `mul_mat`), and every `StreamingConvTranspose2d` runs
//! as an exact polyphase `im2col + mul_mat` + pixel shuffle (zero scatter or overlap-add tail).
//! Each of the `NUM_SLOTS` leased sessions keeps its own streaming time-history leaves in
//! `BufferUsage::State`, zeroed on checkout and reset.

use super::{pack_f32, NUM_SLOTS};
use crate::backend::{metal, BufferStorageMode, DeviceGraphSession, DeviceRuntime};
use crate::mrt3::conv_stream::Conv2dWeights;
use crate::mrt3::fft::FRAME_SPEC_FLOATS;
use crate::mrt3::spectrostream::{
    decoder_grid_channels, decoder_stages, encoder_stages, latent_freq_bins, DecoderUnitWeights,
    EncoderUnitWeights,
};
use crate::mrt3::weights::Mrt3Weights;
use crate::mrt3::{Mrt3Config, MRT3_FRAME_SAMPLES, MRT3_STFT_BINS, MRT3_STFT_HOP};
use crate::yue2_graph::{padded, read_output, write_metal_tensor};
use crate::{DiffusionError, Result};
use makepad_ai_llm::{
    BufferUsage, Context, Graph, InitParams, Op, ScaleMode, TensorId as Id, TensorType as Ty,
    UnaryOp,
};
use std::sync::mpsc::Receiver;

const A: BufferUsage = BufferUsage::Activations;
const STATE: BufferUsage = BufferUsage::State;
const STFT_STEPS: usize = MRT3_FRAME_SAMPLES / MRT3_STFT_HOP; // 4

/// Pack CPU `[T=4, F=480, G=2, C_g=2]` STFT frame into ggml `[F=480, T=4, C_g=2, G=2]` f32 bytes.
pub(super) fn pack_stft_to_gpu(spec: &[f32]) -> Result<Vec<u8>> {
    if spec.len() != FRAME_SPEC_FLOATS {
        return Err(DiffusionError::model(format!(
            "mrt3 gpu codec: expected {FRAME_SPEC_FLOATS} STFT floats, got {}",
            spec.len()
        )));
    }
    let mut out = vec![0.0f32; FRAME_SPEC_FLOATS];
    for t in 0..STFT_STEPS {
        for f in 0..MRT3_STFT_BINS {
            let base = (t * MRT3_STFT_BINS + f) * 4;
            for g in 0..2 {
                for c in 0..2 {
                    let dst = ((g * 2 + c) * STFT_STEPS + t) * MRT3_STFT_BINS + f;
                    out[dst] = spec[base + g * 2 + c];
                }
            }
        }
    }
    Ok(pack_f32(&out))
}

/// Unpack ggml `[F=480, T=4, C_g=2, G=2]` f32 bytes back into CPU `[T=4, F=480, G=2, C_g=2]`.
pub(super) fn unpack_stft_from_gpu(bytes: &[u8]) -> Result<Vec<f32>> {
    if bytes.len() != FRAME_SPEC_FLOATS * 4 {
        return Err(DiffusionError::model(format!(
            "mrt3 gpu codec: expected {} decoded STFT bytes, got {}",
            FRAME_SPEC_FLOATS * 4,
            bytes.len()
        )));
    }
    let raw = read_output(bytes);
    let mut out = vec![0.0f32; FRAME_SPEC_FLOATS];
    for t in 0..STFT_STEPS {
        for f in 0..MRT3_STFT_BINS {
            let base = (t * MRT3_STFT_BINS + f) * 4;
            for g in 0..2 {
                for c in 0..2 {
                    let src = ((g * 2 + c) * STFT_STEPS + t) * MRT3_STFT_BINS + f;
                    out[base + g * 2 + c] = raw[src];
                }
            }
        }
    }
    Ok(out)
}

fn is_shared_bank(w: &Conv2dWeights) -> bool {
    if w.groups <= 1 {
        return false;
    }
    let k_g = w.kernel.len() / w.groups;
    let b_g = w.bias.len() / w.groups;
    w.kernel.chunks_exact(k_g).all(|c| c == &w.kernel[..k_g])
        && w.bias.chunks_exact(b_g).all(|c| c == &w.bias[..b_g])
}

#[derive(Clone, Copy)]
struct ConvLeaf {
    weight: Id,
    bias: Id,
    k_t: usize,
    k_f: usize,
    c_in_g: usize,
    c_out_g: usize,
    groups: usize,
    n_bank: usize,
}

#[derive(Clone, Copy)]
struct ConvTLeaf {
    weight: Id,
    bias: Id,
    k_t_win: usize,
    k_f_win: usize,
    pad_fl: usize,
    pad_fr: usize,
    s_t: usize,
    s_f: usize,
    c_in_g: usize,
    c_out_g: usize,
    groups: usize,
    n_bank: usize,
}

struct EncUnitLeaves {
    conv_3x3: ConvLeaf,
    conv_a: ConvLeaf,
    shortcut: Option<ConvLeaf>,
}

struct DecUnitLeaves {
    conv_t: ConvTLeaf,
    conv_3x3: ConvLeaf,
    shortcut: Option<ConvLeaf>,
}

struct CodecWeights {
    enc_first: ConvLeaf,
    enc_stages: Vec<EncUnitLeaves>,
    enc_bottleneck: EncUnitLeaves,
    enc_out_last: ConvLeaf,
    enc_out_b1: ConvLeaf,
    enc_out_b2: ConvLeaf,
    dec_in_first: ConvLeaf,
    dec_in_b1: ConvLeaf,
    dec_in_b2: ConvLeaf,
    dec_in_res_a: ConvLeaf,
    dec_in_res_b: ConvLeaf,
    dec_stages: Vec<DecUnitLeaves>,
    dec_last: ConvLeaf,
}

fn pack_bf16(v: &[f32]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(v.len() * 2);
    for &x in v {
        let bits = x.to_bits();
        let word = (bits.wrapping_add(0x7fff + ((bits >> 16) & 1)) >> 16) as u16;
        if !x.is_finite() || (word & 0x7f80) == 0x7f80 {
            return Err(DiffusionError::model(format!("mrt3 gpu codec: non-finite BF16 weight {x}")));
        }
        out.extend_from_slice(&word.to_le_bytes());
    }
    Ok(out)
}

fn zero_metal_range(runtime: &metal::MetalRuntime, buf: &metal::MetalBuffer, off: usize, len: usize) -> Result<()> {
    if len == 0 {
        return Ok(());
    }
    let zero = vec![0u8; len.min(4 << 20)];
    for at in (0..len).step_by(zero.len().max(1)) {
        runtime
            .write_buffer(buf, off + at, &zero[..zero.len().min(len - at)])
            .map_err(DiffusionError::model)?;
    }
    runtime.wait_idle().map_err(DiffusionError::model)
}

struct LeafDesc {
    ty: Ty,
    shape: Vec<i64>,
    bytes: usize,
}

#[derive(Default)]
struct LeafPacker {
    leaves: Vec<LeafDesc>,
    sources: Vec<Vec<u8>>,
}

impl LeafPacker {
    fn add_leaf(&mut self, ty: Ty, shape: &[usize], bytes: usize) -> Id {
        let id = self.leaves.len();
        self.leaves.push(LeafDesc { ty, shape: shape.iter().map(|&d| d as i64).collect(), bytes });
        id
    }

    fn add_f32(&mut self, shape: &[usize], data: &[f32]) -> Id {
        let bytes = pack_f32(data);
        let len = bytes.len();
        self.sources.push(bytes);
        self.add_leaf(Ty::F32, shape, len)
    }

    fn add_bf16(&mut self, shape: &[usize], data: &[f32]) -> Result<Id> {
        let bytes = pack_bf16(data)?;
        let len = bytes.len();
        self.sources.push(bytes);
        Ok(self.add_leaf(Ty::BF16, shape, len))
    }

    fn add_state(&mut self, shape: &[usize]) -> Id {
        self.add_leaf(Ty::F32, shape, shape.iter().product::<usize>() * 4)
    }

    fn add_opt_state(&mut self, f: usize, t: usize, c_g: usize, groups: usize) -> Option<Id> {
        (t > 0).then(|| self.add_state(&[f, t, c_g, groups]))
    }

    fn conv(&mut self, w: &Conv2dWeights) -> Result<ConvLeaf> {
        let (cin_g, cout_g) = (w.cin_g(), w.cout_g());
        let n_bank = if is_shared_bank(w) { 1 } else { w.groups };
        let (kt, kf) = (w.k_t, w.k_f);
        let mut packed = vec![0.0f32; n_bank * cout_g * cin_g * kt * kf];
        for g in 0..n_bank {
            for co in 0..cout_g {
                for ci in 0..cin_g {
                    for dt in 0..kt {
                        for df in 0..kf {
                            let src = ((((g * cout_g + co) * kt + dt) * kf + df) * cin_g) + ci;
                            let dst = ((((g * cout_g + co) * cin_g + ci) * kt + dt) * kf) + df;
                            packed[dst] = w.kernel[src];
                        }
                    }
                }
            }
        }
        // Conv weights are stored in BF16 so Metal's simdgroup GEMM dispatches
        // `kernel_mul_mm_bf16_f32` (full f32 exponent range) instead of `f32_f32`,
        // which stages inputs through FP16 and overflows on large decoder activations.
        let weight = if kt == 1 && kf == 1 {
            if n_bank == 1 {
                self.add_bf16(&[cin_g, cout_g], &packed)?
            } else {
                self.add_bf16(&[cin_g, cout_g, n_bank], &packed)?
            }
        } else {
            self.add_bf16(&[kf, kt, cin_g, cout_g * n_bank], &packed)?
        };
        let bias = if n_bank == 1 {
            self.add_f32(&[cout_g, 1], &w.bias[..cout_g])
        } else {
            self.add_f32(&[cout_g, 1, n_bank], &w.bias)
        };
        Ok(ConvLeaf { weight, bias, k_t: kt, k_f: kf, c_in_g: cin_g, c_out_g: cout_g, groups: w.groups, n_bank })
    }

    fn conv_t(&mut self, w: &Conv2dWeights, stride: (usize, usize)) -> Result<ConvTLeaf> {
        let (s_t, s_f) = stride;
        let (kt, kf) = (w.k_t, w.k_f);
        if kt % s_t != 0 || kf % s_f != 0 {
            return Err(DiffusionError::model(format!(
                "mrt3 gpu codec: conv_transpose kernel ({kt},{kf}) not divisible by stride ({s_t},{s_f})"
            )));
        }
        let (m_t, m_f) = (kt / s_t, kf / s_f);
        let trim_l = (kf - s_f) / 2;
        let (mut min_df, mut max_df) = (isize::MAX, isize::MIN);
        for rf in 0..s_f {
            let base_f = (rf + trim_l) / s_f;
            for p_f in 0..m_f {
                let d = base_f as isize - p_f as isize;
                min_df = min_df.min(d);
                max_df = max_df.max(d);
            }
        }
        let pad_fl = (-min_df).max(0) as usize;
        let pad_fr = max_df.max(0) as usize;
        if pad_fr < pad_fl {
            return Err(DiffusionError::model(format!(
                "mrt3 gpu codec: conv_transpose asymmetric left pad ({pad_fl} > {pad_fr})"
            )));
        }
        let k_f_win = (max_df - min_df + 1) as usize;
        let k_t_win = m_t;
        let (cin_g, cout_g) = (w.cin_g(), w.cout_g());
        let shared = is_shared_bank(w);
        let n_bank = if shared { 1 } else { w.groups };
        let n_out_poly = s_f * s_t * cout_g;
        let mut packed = vec![0.0f32; n_bank * n_out_poly * cin_g * k_t_win * k_f_win];
        for g in 0..n_bank {
            for co in 0..cout_g {
                for rt in 0..s_t {
                    for rf in 0..s_f {
                        let out_row = (co * s_t + rt) * s_f + rf;
                        let u = rf + trim_l;
                        let (base_f, rem_f) = (u / s_f, u % s_f);
                        for p_t in 0..m_t {
                            let dt = p_t * s_t + rt;
                            let dt_win = k_t_win - 1 - p_t;
                            for p_f in 0..m_f {
                                let df = p_f * s_f + rem_f;
                                let delta_f = base_f as isize - p_f as isize;
                                let df_win = (delta_f - min_df) as usize;
                                for ci in 0..cin_g {
                                    let src = (((g * cin_g + ci) * kt + dt) * kf + df) * cout_g + co;
                                    let dst = ((((g * n_out_poly + out_row) * cin_g + ci) * k_t_win + dt_win)
                                        * k_f_win)
                                        + df_win;
                                    packed[dst] = w.kernel[src];
                                }
                            }
                        }
                    }
                }
            }
        }
        let weight = self.add_bf16(&[k_f_win, k_t_win, cin_g, n_out_poly * n_bank], &packed)?;
        let bias = if n_bank == 1 {
            self.add_f32(&[1, 1, cout_g, 1], &w.bias[..cout_g])
        } else {
            self.add_f32(&[1, 1, cout_g, n_bank], &w.bias)
        };
        Ok(ConvTLeaf {
            weight, bias, k_t_win, k_f_win, pad_fl, pad_fr, s_t, s_f,
            c_in_g: cin_g, c_out_g: cout_g, groups: w.groups, n_bank,
        })
    }

    fn enc_unit(&mut self, u: &EncoderUnitWeights) -> Result<EncUnitLeaves> {
        Ok(EncUnitLeaves {
            conv_3x3: self.conv(&u.conv_3x3)?,
            conv_a: self.conv(&u.conv_a)?,
            shortcut: u.shortcut.as_ref().map(|s| self.conv(s)).transpose()?,
        })
    }

    fn dec_unit(&mut self, u: &DecoderUnitWeights, stride: (usize, usize)) -> Result<DecUnitLeaves> {
        Ok(DecUnitLeaves {
            conv_t: self.conv_t(&u.conv_t, stride)?,
            conv_3x3: self.conv(&u.conv_3x3)?,
            shortcut: u.shortcut.as_ref().map(|s| self.conv(s)).transpose()?,
        })
    }
}

struct EncSlotState {
    first: Option<Id>,
    stages: Vec<(Option<Id>, Option<Id>)>,
    bottleneck: (Option<Id>, Option<Id>),
}

struct DecSlotState {
    in_res_a: Option<Id>,
    in_res_b: Option<Id>,
    stages: Vec<(Option<Id>, Option<Id>)>,
    last: Option<Id>,
}

/// Host-packed description of SpectroStream's graph leaves and state slots, sent to the worker.
pub(super) struct CodecPlan {
    weights: CodecWeights,
    weight_count: usize,
    leaves: Vec<LeafDesc>,
    enc_input: Id,
    dec_input: Id,
    enc_states: Vec<EncSlotState>,
    dec_states: Vec<DecSlotState>,
    enc_id_ranges: [(usize, usize); NUM_SLOTS],
    dec_id_ranges: [(usize, usize); NUM_SLOTS],
}

impl CodecPlan {
    pub fn describe(w: &Mrt3Weights) -> Result<(Self, Vec<Vec<u8>>)> {
        let cfg = &w.config;
        cfg.validate()?;
        let enc_specs = encoder_stages(cfg);
        let dec_specs = decoder_stages(cfg);
        let se = &w.spectro_enc;
        let sd = &w.spectro_dec;
        if se.stages.len() != enc_specs.len() || sd.stages.len() != dec_specs.len() {
            return Err(DiffusionError::model(format!(
                "mrt3 gpu codec: stage count mismatch (enc {}, dec {})",
                se.stages.len(),
                sd.stages.len()
            )));
        }

        let mut p = LeafPacker::default();
        let weights = CodecWeights {
            enc_first: p.conv(&se.base_conv_first)?,
            enc_stages: se.stages.iter().map(|u| p.enc_unit(u)).collect::<Result<Vec<_>>>()?,
            enc_bottleneck: p.enc_unit(&se.bottleneck)?,
            enc_out_last: p.conv(&se.out_last)?,
            enc_out_b1: p.conv(&se.out_b1)?,
            enc_out_b2: p.conv(&se.out_b2)?,
            dec_in_first: p.conv(&sd.in_first)?,
            dec_in_b1: p.conv(&sd.in_b1)?,
            dec_in_b2: p.conv(&sd.in_b2)?,
            dec_in_res_a: p.conv(&sd.in_res_a)?,
            dec_in_res_b: p.conv(&sd.in_res_b)?,
            dec_stages: sd
                .stages
                .iter()
                .zip(dec_specs)
                .map(|(u, s)| p.dec_unit(u, s.stride))
                .collect::<Result<Vec<_>>>()?,
            dec_last: p.conv(&sd.base_conv_last)?,
        };
        let weight_count = p.sources.len();

        let enc_input = p.add_state(&[MRT3_STFT_BINS, STFT_STEPS, 2, cfg.channel_splits]);
        let dec_input = p.add_state(&[cfg.rvq_dim]);

        let mut enc_states = Vec::with_capacity(NUM_SLOTS);
        let mut dec_states = Vec::with_capacity(NUM_SLOTS);
        let mut enc_id_ranges = [(0usize, 0usize); NUM_SLOTS];
        let mut dec_id_ranges = [(0usize, 0usize); NUM_SLOTS];

        let latent_f = latent_freq_bins(cfg);
        let grid_c = decoder_grid_channels(cfg);
        for slot in 0..NUM_SLOTS {
            let e_start = p.leaves.len();
            let first = p.add_opt_state(MRT3_STFT_BINS, cfg.conv_kernel.0.saturating_sub(1), 2, cfg.channel_splits);
            let mut stages = Vec::with_capacity(enc_specs.len());
            for s in enc_specs {
                let h0 = p.add_opt_state(s.freq_in, 2, s.c_in / s.groups, s.groups);
                let h1 = p.add_opt_state(s.freq_in, s.kernel.0.saturating_sub(s.stride.0), s.c_in / s.groups, s.groups);
                stages.push((h0, h1));
            }
            let last = enc_specs[6];
            let bottleneck = (
                p.add_opt_state(last.freq_out, 2, last.c_out, 1),
                p.add_opt_state(last.freq_out, 2, last.c_out, 1),
            );
            enc_id_ranges[slot] = (e_start, p.leaves.len());
            enc_states.push(EncSlotState { first, stages, bottleneck });

            let d_start = p.leaves.len();
            let in_res_a = p.add_opt_state(latent_f, 2, grid_c, 1);
            let in_res_b = p.add_opt_state(latent_f, 2, grid_c, 1);
            let mut dstages = Vec::with_capacity(dec_specs.len());
            for (k, s) in dec_specs.iter().enumerate() {
                let ht = p.add_opt_state(s.freq_in, weights.dec_stages[k].conv_t.k_t_win - 1, s.c_in / s.groups, s.groups);
                let h3 = p.add_opt_state(s.freq_out, 2, s.c_out / s.groups, s.groups);
                dstages.push((ht, h3));
            }
            let last = p.add_opt_state(MRT3_STFT_BINS, cfg.conv_kernel.0.saturating_sub(1), cfg.dec_base_depth, cfg.channel_splits);
            dec_id_ranges[slot] = (d_start, p.leaves.len());
            dec_states.push(DecSlotState { in_res_a, in_res_b, stages: dstages, last });
        }

        let plan = Self {
            weights,
            weight_count,
            leaves: p.leaves,
            enc_input,
            dec_input,
            enc_states,
            dec_states,
            enc_id_ranges,
            dec_id_ranges,
        };
        Ok((plan, p.sources))
    }
}

type Ir<T> = std::result::Result<T, String>;

struct GraphBuilder<'a> {
    ctx: &'a mut Context,
    graph: Graph,
}

impl GraphBuilder<'_> {
    fn elu(&mut self, x: Id) -> Ir<Id> {
        self.ctx.unary(x, UnaryOp::Elu, A)
    }

    fn add(&mut self, a: Id, b: Id) -> Ir<Id> {
        self.ctx.binary_like_a(Op::Add, a, b, A)
    }

    #[allow(clippy::too_many_arguments)]
    fn concat_and_update_hist(
        &mut self,
        hist: Id,
        x: Id,
        f_in: usize,
        t_in: usize,
        pad_left: usize,
        c_in_g: usize,
        groups: usize,
    ) -> Ir<Id> {
        let seq = self.ctx.concat(hist, x, 1, A)?;
        let t_seq = pad_left + t_in;
        let nb1 = f_in * 4;
        let nb2 = nb1 * t_seq;
        let nb3 = nb2 * c_in_g;
        let tail = self.ctx.view_4d(
            seq,
            f_in as i64,
            pad_left as i64,
            c_in_g as i64,
            groups as i64,
            nb1,
            nb2,
            nb3,
            t_in * nb1,
        )?;
        let upd = self.ctx.cpy(tail, hist, STATE)?;
        self.graph.build_forward_expand(self.ctx, upd)?;
        Ok(seq)
    }

    #[allow(clippy::too_many_arguments)]
    fn conv2d(
        &mut self,
        x: Id,
        w: ConvLeaf,
        hist: Option<Id>,
        f_in: usize,
        t_in: usize,
        stride: (usize, usize),
    ) -> Ir<Id> {
        let (s_t, s_f) = stride;
        let t_out = t_in / s_t;
        let f_out = f_in.div_ceil(s_f);
        let pad_left = w.k_t.saturating_sub(s_t);
        let seq = match hist {
            Some(h) if pad_left > 0 => {
                self.concat_and_update_hist(h, x, f_in, t_in, pad_left, w.c_in_g, w.groups)?
            }
            _ => x,
        };
        if w.k_t == 1 && w.k_f == 1 && s_t == 1 && s_f == 1 {
            let xc = if f_in == 1 && t_in == 1 {
                if w.n_bank == 1 {
                    self.ctx.reshape(seq, &[w.c_in_g as i64, w.groups as i64])?
                } else {
                    self.ctx.reshape(seq, &[w.c_in_g as i64, 1, w.groups as i64])?
                }
            } else {
                let p = self.ctx.permute(seq, [1, 2, 0, 3])?;
                let c = self.ctx.cont(p)?;
                if w.n_bank == 1 {
                    self.ctx.reshape(c, &[w.c_in_g as i64, (f_in * t_in * w.groups) as i64])?
                } else {
                    self.ctx.reshape(c, &[w.c_in_g as i64, (f_in * t_in) as i64, w.groups as i64])?
                }
            };
            let y = self.ctx.mul_mat(w.weight, xc, A)?;
            let y = self.add(y, w.bias)?;
            if f_in == 1 && t_in == 1 {
                return self.ctx.reshape(y, &[1, 1, w.c_out_g as i64, w.groups as i64]);
            }
            let y = self.ctx.reshape(y, &[w.c_out_g as i64, f_out as i64, t_out as i64, w.groups as i64])?;
            let p = self.ctx.permute(y, [2, 0, 1, 3])?;
            return self.ctx.cont(p);
        }
        let pad_f = ((f_out - 1) * s_f + w.k_f).saturating_sub(f_in);
        let pad_fl = pad_f / 2;
        let pad_fr = pad_f - pad_fl;
        let seq = if pad_fr > pad_fl {
            self.ctx.pad_ext(seq, 0, (pad_fr - pad_fl) as i64, 0, 0, 0, 0, 0, 0, A)?
        } else {
            seq
        };
        let col = self.ctx.im2col(w.weight, seq, s_f as i32, s_t as i32, pad_fl as i32, 0, 1, 1, true, Ty::F32, A)?;
        let chw = (w.c_in_g * w.k_t * w.k_f) as i64;
        let y = if w.n_bank == 1 {
            let wm = self.ctx.reshape(w.weight, &[chw, w.c_out_g as i64])?;
            let cm = self.ctx.reshape(col, &[chw, (f_out * t_out * w.groups) as i64])?;
            self.ctx.mul_mat(wm, cm, A)?
        } else {
            let wm = self.ctx.reshape(w.weight, &[chw, w.c_out_g as i64, w.groups as i64])?;
            let cm = self.ctx.reshape(col, &[chw, (f_out * t_out) as i64, w.groups as i64])?;
            self.ctx.mul_mat(wm, cm, A)?
        };
        let y = self.add(y, w.bias)?;
        let y = self.ctx.reshape(y, &[w.c_out_g as i64, f_out as i64, t_out as i64, w.groups as i64])?;
        let p = self.ctx.permute(y, [2, 0, 1, 3])?;
        self.ctx.cont(p)
    }

    fn conv_transpose2d(&mut self, x: Id, w: ConvTLeaf, hist: Option<Id>, f_in: usize, t_in: usize) -> Ir<Id> {
        let hist_t = w.k_t_win - 1;
        let seq = match hist {
            Some(h) if hist_t > 0 => self.concat_and_update_hist(h, x, f_in, t_in, hist_t, w.c_in_g, w.groups)?,
            _ => x,
        };
        let seq = if w.pad_fr > w.pad_fl {
            self.ctx.pad_ext(seq, 0, (w.pad_fr - w.pad_fl) as i64, 0, 0, 0, 0, 0, 0, A)?
        } else {
            seq
        };
        let col = self.ctx.im2col(w.weight, seq, 1, 1, w.pad_fl as i32, 0, 1, 1, true, Ty::F32, A)?;
        let chw = (w.c_in_g * w.k_t_win * w.k_f_win) as i64;
        let n_out_poly = (w.s_f * w.s_t * w.c_out_g) as i64;
        let y = if w.n_bank == 1 {
            let wm = self.ctx.reshape(w.weight, &[chw, n_out_poly])?;
            let cm = self.ctx.reshape(col, &[chw, (f_in * t_in * w.groups) as i64])?;
            self.ctx.mul_mat(wm, cm, A)?
        } else {
            let wm = self.ctx.reshape(w.weight, &[chw, n_out_poly, w.groups as i64])?;
            let cm = self.ctx.reshape(col, &[chw, (f_in * t_in) as i64, w.groups as i64])?;
            self.ctx.mul_mat(wm, cm, A)?
        };
        let (f_out, t_out) = (f_in * w.s_f, t_in * w.s_t);
        let y = self.ctx.reshape(y, &[w.s_f as i64, (w.s_t * w.c_out_g) as i64, f_in as i64, (t_in * w.groups) as i64])?;
        let y = self.ctx.permute(y, [0, 2, 1, 3])?;
        let y = self.ctx.cont(y)?;
        let y = if w.s_t == 1 {
            let y = self.ctx.reshape(y, &[f_out as i64, w.c_out_g as i64, t_in as i64, w.groups as i64])?;
            let p = self.ctx.permute(y, [0, 2, 1, 3])?;
            self.ctx.cont(p)?
        } else if w.groups == 1 {
            let y = self.ctx.reshape(y, &[f_out as i64, w.s_t as i64, w.c_out_g as i64, t_in as i64])?;
            let p = self.ctx.permute(y, [0, 1, 3, 2])?;
            let c = self.ctx.cont(p)?;
            self.ctx.reshape(c, &[f_out as i64, t_out as i64, w.c_out_g as i64, 1])?
        } else {
            let y = self.ctx.reshape(y, &[f_out as i64, w.s_t as i64, w.c_out_g as i64, (t_in * w.groups) as i64])?;
            let (nb1, nb2, nb3) = (f_out * 4, f_out * 4 * w.s_t, f_out * 4 * w.s_t * w.c_out_g);
            let mut parts = Vec::with_capacity(w.groups);
            for g in 0..w.groups {
                let v = self.ctx.view_4d(y, f_out as i64, w.s_t as i64, w.c_out_g as i64, t_in as i64, nb1, nb2, nb3, g * t_in * nb3)?;
                let p = self.ctx.permute(v, [0, 1, 3, 2])?;
                let c = self.ctx.cont(p)?;
                parts.push(self.ctx.reshape(c, &[f_out as i64, t_out as i64, w.c_out_g as i64, 1])?);
            }
            let mut acc = parts[0];
            for &part in &parts[1..] {
                acc = self.ctx.concat(acc, part, 3, A)?;
            }
            acc
        };
        self.add(y, w.bias)
    }

    fn avg_pool_2d(&mut self, x: Id, f_in: usize, t_in: usize, c_g: usize, groups: usize, stride: (usize, usize)) -> Ir<Id> {
        let (s_t, s_f) = stride;
        let (f_out, t_out) = (f_in / s_f, t_in / s_t);
        let mut y = x;
        if s_f > 1 {
            y = self.ctx.reshape(y, &[s_f as i64, f_out as i64, t_in as i64, (c_g * groups) as i64])?;
            y = self.ctx.sum_rows(y, A)?;
            y = self.ctx.scale(y, 1.0 / s_f as f32, A)?;
            y = self.ctx.reshape(y, &[f_out as i64, t_in as i64, c_g as i64, groups as i64])?;
        }
        if s_t > 1 {
            y = self.ctx.reshape(y, &[f_out as i64, s_t as i64, t_out as i64, (c_g * groups) as i64])?;
            y = self.ctx.permute(y, [1, 0, 2, 3])?;
            y = self.ctx.cont(y)?;
            y = self.ctx.sum_rows(y, A)?;
            y = self.ctx.scale(y, 1.0 / s_t as f32, A)?;
            y = self.ctx.reshape(y, &[f_out as i64, t_out as i64, c_g as i64, groups as i64])?;
        }
        Ok(y)
    }

    fn build_encoder(mut self, cfg: &Mrt3Config, w: &CodecWeights, st: &EncSlotState, input: Id) -> Ir<(Graph, Id)> {
        let mut x = self.conv2d(input, w.enc_first, st.first, MRT3_STFT_BINS, STFT_STEPS, (1, 1))?;
        let specs = encoder_stages(cfg);
        for (i, (uw, spec)) in w.enc_stages.iter().zip(specs).enumerate() {
            let (h0, h1) = st.stages[i];
            if i == cfg.channel_recombo_block {
                x = self.ctx.reshape(x, &[spec.freq_in as i64, spec.t_in as i64, spec.c_in as i64, 1])?;
            }
            let main = self.elu(x)?;
            let main = self.conv2d(main, uw.conv_3x3, h0, spec.freq_in, spec.t_in, (1, 1))?;
            let main = self.elu(main)?;
            let main = self.conv2d(main, uw.conv_a, h1, spec.freq_in, spec.t_in, spec.stride)?;
            let mut short = if spec.stride != (1, 1) {
                self.avg_pool_2d(x, spec.freq_in, spec.t_in, spec.c_in / spec.groups, spec.groups, spec.stride)?
            } else {
                x
            };
            if let Some(sc) = uw.shortcut {
                short = self.conv2d(short, sc, None, spec.freq_out, spec.t_in / spec.stride.0, (1, 1))?;
            }
            x = self.add(main, short)?;
        }
        let last = specs[6];
        let b_main = self.elu(x)?;
        let b_main = self.conv2d(b_main, w.enc_bottleneck.conv_3x3, st.bottleneck.0, last.freq_out, 1, (1, 1))?;
        let b_main = self.elu(b_main)?;
        let b_main = self.conv2d(b_main, w.enc_bottleneck.conv_a, st.bottleneck.1, last.freq_out, 1, (1, 1))?;
        x = self.add(b_main, x)?;
        let p = self.ctx.permute(x, [1, 2, 0, 3])?;
        let c = self.ctx.cont(p)?;
        let flat = self.ctx.reshape(c, &[1, 1, (last.freq_out * last.c_out) as i64, 1])?;
        let a = self.conv2d(flat, w.enc_out_last, None, 1, 1, (1, 1))?;
        let b = self.elu(flat)?;
        let b = self.conv2d(b, w.enc_out_b1, None, 1, 1, (1, 1))?;
        let b = self.elu(b)?;
        let b = self.conv2d(b, w.enc_out_b2, None, 1, 1, (1, 1))?;
        let out = self.add(a, b)?;
        let out = self.ctx.reshape(out, &[cfg.rvq_dim as i64])?;
        self.graph.build_forward_expand(self.ctx, out)?;
        self.graph.add_leaf(out);
        Ok((self.graph, out))
    }

    fn build_decoder(mut self, cfg: &Mrt3Config, w: &CodecWeights, st: &DecSlotState, input: Id) -> Ir<(Graph, Id)> {
        let latent_f = latent_freq_bins(cfg);
        let grid_c = decoder_grid_channels(cfg);
        let x0 = self.ctx.reshape(input, &[1, 1, cfg.rvq_dim as i64, 1])?;
        let a = self.conv2d(x0, w.dec_in_first, None, 1, 1, (1, 1))?;
        let b = self.conv2d(x0, w.dec_in_b1, None, 1, 1, (1, 1))?;
        let b = self.elu(b)?;
        let b = self.conv2d(b, w.dec_in_b2, None, 1, 1, (1, 1))?;
        let flat = self.add(a, b)?;
        let flat = self.ctx.reshape(flat, &[grid_c as i64, latent_f as i64, 1, 1])?;
        let p = self.ctx.permute(flat, [2, 0, 1, 3])?;
        let x = self.ctx.cont(p)?;
        let r = self.elu(x)?;
        let r = self.conv2d(r, w.dec_in_res_a, st.in_res_a, latent_f, 1, (1, 1))?;
        let r = self.elu(r)?;
        let r = self.conv2d(r, w.dec_in_res_b, st.in_res_b, latent_f, 1, (1, 1))?;
        let mut x = self.add(x, r)?;
        let specs = decoder_stages(cfg);
        let mut cur_groups = 1usize;
        for (k, (uw, spec)) in w.dec_stages.iter().zip(specs).enumerate() {
            let (ht, h3) = st.stages[k];
            if cur_groups != spec.groups {
                x = self.ctx.reshape(
                    x,
                    &[spec.freq_in as i64, spec.t_in as i64, (spec.c_in / spec.groups) as i64, spec.groups as i64],
                )?;
                cur_groups = spec.groups;
            }
            let t_out = spec.t_in * spec.stride.0;
            let main = self.elu(x)?;
            let main = self.conv_transpose2d(main, uw.conv_t, ht, spec.freq_in, spec.t_in)?;
            let main = self.elu(main)?;
            let main = self.conv2d(main, uw.conv_3x3, h3, spec.freq_out, t_out, (1, 1))?;
            let short = match uw.shortcut {
                Some(sc) => self.conv2d(x, sc, None, spec.freq_in, spec.t_in, (1, 1))?,
                None => x,
            };
            let short = if spec.stride != (1, 1) {
                self.ctx.upscale_ext(
                    short,
                    spec.freq_out as i64,
                    t_out as i64,
                    (spec.c_out / spec.groups) as i64,
                    spec.groups as i64,
                    ScaleMode::Nearest,
                    false,
                    false,
                    A,
                )?
            } else {
                short
            };
            x = self.add(main, short)?;
        }
        let x = self.elu(x)?;
        let out = self.conv2d(x, w.dec_last, st.last, MRT3_STFT_BINS, STFT_STEPS, (1, 1))?;
        self.graph.build_forward_expand(self.ctx, out)?;
        self.graph.add_leaf(out);
        Ok((self.graph, out))
    }
}

pub(super) struct CodecGpu {
    enc_sessions: Vec<DeviceGraphSession>,
    dec_sessions: Vec<DeviceGraphSession>,
    ctx: Context,
    enc_input: Id,
    dec_input: Id,
    enc_outputs: Vec<Id>,
    dec_outputs: Vec<Id>,
    rvq_dim: usize,
    slot_enc_state: [(usize, usize); NUM_SLOTS],
    slot_dec_state: [(usize, usize); NUM_SLOTS],
    enc_dirty: [bool; NUM_SLOTS],
    dec_dirty: [bool; NUM_SLOTS],
    main_buffer: metal::MetalBuffer,
    runtime: metal::MetalRuntime,
}

impl CodecGpu {
    pub fn supports(rt: &DeviceRuntime) -> bool {
        matches!(rt, DeviceRuntime::Metal(runtime) if runtime.features().has_bfloat)
    }

    pub fn compile(
        rt: &DeviceRuntime,
        cfg: &Mrt3Config,
        plan: CodecPlan,
        upload: &Receiver<Vec<u8>>,
    ) -> Result<Self> {
        let DeviceRuntime::Metal(runtime) = rt else {
            return Err(DiffusionError::model("MRT3 GPU codec requires Metal with BF16"));
        };
        let total_bytes = plan
            .leaves
            .iter()
            .try_fold(0usize, |acc, l| acc.checked_add(padded(l.bytes)))
            .ok_or_else(|| DiffusionError::model("MRT3 Metal codec arena size overflow"))?;
        let mut ctx = Context::new(InitParams { mem_size: total_bytes, mem_buffer: Some(Vec::new()), no_alloc: false });
        for (i, l) in plan.leaves.iter().enumerate() {
            let usage = if i < plan.weight_count { BufferUsage::Weights } else { BufferUsage::State };
            ctx.new_tensor(l.ty, l.shape.len(), &l.shape, usage).map_err(DiffusionError::model)?;
        }
        ctx.set_no_alloc(true);

        let mut enc_graphs = Vec::with_capacity(NUM_SLOTS);
        let mut enc_outputs = Vec::with_capacity(NUM_SLOTS);
        let mut dec_graphs = Vec::with_capacity(NUM_SLOTS);
        let mut dec_outputs = Vec::with_capacity(NUM_SLOTS);
        for slot in 0..NUM_SLOTS {
            let (eg, eo) = GraphBuilder { ctx: &mut ctx, graph: Graph::new() }
                .build_encoder(cfg, &plan.weights, &plan.enc_states[slot], plan.enc_input)
                .map_err(DiffusionError::model)?;
            enc_graphs.push(eg);
            enc_outputs.push(eo);
            let (dg, do_) = GraphBuilder { ctx: &mut ctx, graph: Graph::new() }
                .build_decoder(cfg, &plan.weights, &plan.dec_states[slot], plan.dec_input)
                .map_err(DiffusionError::model)?;
            dec_graphs.push(dg);
            dec_outputs.push(do_);
        }

        let ro_split: usize = ctx.tensors()[..plan.weight_count].iter().map(|t| padded(t.nbytes())).sum();
        if ctx.tensors()[plan.weight_count].data_offset != Some(ro_split) {
            return Err(DiffusionError::model("MRT3 Metal codec weight arena is not contiguous"));
        }
        let prepared_enc: Vec<_> = enc_graphs
            .iter()
            .map(|g| metal::prepare_graph(&ctx, g, runtime.features()).map_err(DiffusionError::model))
            .collect::<Result<Vec<_>>>()?;
        let prepared_dec: Vec<_> = dec_graphs
            .iter()
            .map(|g| metal::prepare_graph(&ctx, g, runtime.features()).map_err(DiffusionError::model))
            .collect::<Result<Vec<_>>>()?;
        let main_end = prepared_enc.iter().chain(&prepared_dec).map(|p| p.main_buffer_size).max().unwrap_or(0);
        let ro_buffer = runtime.create_buffer(ro_split.max(1), BufferStorageMode::Shared).map_err(DiffusionError::model)?;
        let main_buffer = runtime
            .create_buffer(main_end.saturating_sub(ro_split).max(1), BufferStorageMode::Shared)
            .map_err(DiffusionError::model)?;
        let buffers = metal::MetalContextBuffers { ro_buffer: Some(ro_buffer), ro_split, main_buffer: main_buffer.clone() };
        zero_metal_range(runtime, &main_buffer, 0, ctx.used_mem().saturating_sub(ro_split))?;

        let make_sessions = |preps: &[metal::MetalPreparedGraph]| -> Result<Vec<DeviceGraphSession>> {
            preps
                .iter()
                .map(|prep| {
                    metal::MetalGraphSession::from_runtime_with_context_buffers(
                        runtime.clone(), prep, &buffers, BufferStorageMode::Shared,
                    )
                    .map(DeviceGraphSession::Metal)
                    .map_err(DiffusionError::model)
                })
                .collect()
        };
        let enc_sessions = make_sessions(&prepared_enc)?;
        let dec_sessions = make_sessions(&prepared_dec)?;

        for id in 0..plan.weight_count {
            let bytes = upload.recv().map_err(|_| DiffusionError::model("MRT3 codec weight uploader disconnected"))?;
            write_metal_tensor(&enc_sessions[0], &ctx, id, &bytes)?;
        }

        let byte_range = |ctx: &Context, (start_id, end_id): (usize, usize)| -> Result<(usize, usize)> {
            let mut min_off = usize::MAX;
            let mut max_end = 0usize;
            for id in start_id..end_id {
                let t = ctx.tensor(id).ok_or_else(|| DiffusionError::model("mrt3 codec state tensor"))?;
                if let Some(off) = t.data_offset {
                    min_off = min_off.min(off);
                    max_end = max_end.max(off + padded(t.nbytes()));
                }
            }
            if min_off == usize::MAX {
                return Ok((0, 0));
            }
            Ok((min_off - ro_split, max_end - min_off))
        };
        let slot_enc_state = [byte_range(&ctx, plan.enc_id_ranges[0])?, byte_range(&ctx, plan.enc_id_ranges[1])?];
        let slot_dec_state = [byte_range(&ctx, plan.dec_id_ranges[0])?, byte_range(&ctx, plan.dec_id_ranges[1])?];

        Ok(Self {
            enc_sessions,
            dec_sessions,
            ctx,
            enc_input: plan.enc_input,
            dec_input: plan.dec_input,
            enc_outputs,
            dec_outputs,
            rvq_dim: cfg.rvq_dim,
            slot_enc_state,
            slot_dec_state,
            enc_dirty: [false; NUM_SLOTS],
            dec_dirty: [false; NUM_SLOTS],
            main_buffer,
            runtime: runtime.clone(),
        })
    }

    pub fn mark_dirty(&mut self, slot: usize) {
        self.enc_dirty[slot] = true;
        self.dec_dirty[slot] = true;
    }

    pub fn reset(&mut self, slot: usize, enc: bool, dec: bool) -> Result<()> {
        if enc {
            self.enc_dirty[slot] = true;
            let (off, len) = self.slot_enc_state[slot];
            zero_metal_range(&self.runtime, &self.main_buffer, off, len)?;
            self.enc_dirty[slot] = false;
        }
        if dec {
            self.dec_dirty[slot] = true;
            let (off, len) = self.slot_dec_state[slot];
            zero_metal_range(&self.runtime, &self.main_buffer, off, len)?;
            self.dec_dirty[slot] = false;
        }
        Ok(())
    }

    pub fn encode_latent(&mut self, slot: usize, spec: &[f32]) -> Result<Vec<f32>> {
        let packed = pack_stft_to_gpu(spec)?;
        if self.enc_dirty[slot] {
            self.reset(slot, true, false)?;
        }
        let out_id = self.enc_outputs[slot];
        let run = self.enc_sessions[slot].execute(&self.ctx, &[(self.enc_input, packed.as_slice())], &[out_id])?;
        let bytes = run
            .outputs
            .get(&out_id)
            .ok_or_else(|| DiffusionError::model("MRT3 GPU encoder returned no latent"))?;
        if bytes.len() != self.rvq_dim * 4 {
            return Err(DiffusionError::model(format!(
                "MRT3 GPU encoder returned {} bytes, expected {}",
                bytes.len(),
                self.rvq_dim * 4
            )));
        }
        Ok(read_output(bytes))
    }

    pub fn decode_spec(&mut self, slot: usize, latent: &[f32]) -> Result<Vec<f32>> {
        if latent.len() != self.rvq_dim {
            return Err(DiffusionError::model(format!(
                "mrt3 gpu codec: expected {} latent floats, got {}",
                self.rvq_dim,
                latent.len()
            )));
        }
        let packed = pack_f32(latent);
        if self.dec_dirty[slot] {
            self.reset(slot, false, true)?;
        }
        let out_id = self.dec_outputs[slot];
        let run = self.dec_sessions[slot].execute(&self.ctx, &[(self.dec_input, packed.as_slice())], &[out_id])?;
        let bytes = run
            .outputs
            .get(&out_id)
            .ok_or_else(|| DiffusionError::model("MRT3 GPU decoder returned no spectrum"))?;
        unpack_stft_from_gpu(bytes)
    }
}
