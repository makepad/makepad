/***********************************************************************
Copyright (c) 2006-2011, Skype Limited. All rights reserved.
Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:
- Redistributions of source code must retain the above copyright notice,
this list of conditions and the following disclaimer.
- Redistributions in binary form must reproduce the above copyright
notice, this list of conditions and the following disclaimer in the
documentation and/or other materials provided with the distribution.
- Neither the name of Internet Society, IETF or IETF Trust, nor the
names of specific contributors, may be used to endorse or promote
products derived from this software without specific prior written
permission.
THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER OR CONTRIBUTORS BE
LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR
CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF
SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS
INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN
CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE)
ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
POSSIBILITY OF SUCH DAMAGE.
***********************************************************************/
// Ported to Rust from libopus 1.5.2 silk/PLC.c, silk/PLC.h, silk/sum_sqr_shift.c.

use super::{
    bwexpander::bwexpander,
    decode_core::{analysis_filter, ltp_prediction, synth_sample},
    lpc_inv_pred_gain::lpc_inverse_pred_gain,
    macros::*,
    *,
};

pub(super) const HARM_ATT_Q15: [i16; 2] = [32440, 31130];
pub(super) const PLC_RAND_ATTENUATE_V_Q15: [i16; 2] = [31130, 26214];
pub(super) const PLC_RAND_ATTENUATE_UV_Q15: [i16; 2] = [32440, 29491];
const RAND_BUF_SIZE: usize = 128;

#[derive(Default)]
pub(super) struct Plc {
    pitch_q8: i32,
    b_q14: [i16; LTP_ORDER],
    a_q12: [i16; MAX_LPC_ORDER],
    last_lost: bool,
    seed: i32,
    pub(super) rand_scale_q14: i16,
    energy: i32,
    energy_shift: i32,
    ltp_scale_q14: i16,
    pub(super) gains_q16: [i32; 2],
    fs_khz: i32,
    nb_subfr: usize,
    subframe: usize,
}

impl Plc {
    pub(super) fn reset(&mut self, frame: usize) {
        self.pitch_q8 = (frame as i32) << 7;
        self.gains_q16 = [65536; 2];
        self.subframe = 20;
        self.nb_subfr = 2;
    }
}

// Accumulate pairs before shifting, including the tail for an odd length.
fn sum_sqr_shift(input: &[i16]) -> (i32, i32) {
    let accumulate = |initial: u32, shift: i32| {
        let mut energy = initial;
        for pair in input.chunks(2) {
            let mut sum = 0u32;
            for &sample in pair {
                sum = sum.wrapping_add(i32::from(sample).pow(2) as u32);
            }
            energy = energy.wrapping_add(sum >> shift);
        }
        energy as i32
    };
    let shift = input.len().ilog2() as i32;
    let estimate = accumulate(input.len() as u32, shift);
    let shift = (shift + 3 - clz32(estimate)).max(0);
    (accumulate(0, shift), shift)
}

impl Channel {
    pub(super) fn plc(&mut self, ctrl: &mut DecoderControl, frame: &mut [i16], lost: bool) {
        if self.plc.fs_khz != self.params.fs_khz {
            self.plc.reset(self.frame);
            self.plc.fs_khz = self.params.fs_khz;
        }
        if lost {
            self.conceal(ctrl, frame);
            self.params.loss_cnt += 1;
        } else {
            self.update_plc(ctrl);
        }
    }

    fn update_plc(&mut self, ctrl: &DecoderControl) {
        let p = &self.params;
        let plc = &mut self.plc;
        self.prev_signal = p.indices.signal_type;
        plc.b_q14.fill(0);
        if self.prev_signal == TYPE_VOICED {
            let mut best = 0;
            for j in 0..p.nb_subfr {
                if (j * self.subframe) as i32 >= ctrl.pitch_l[p.nb_subfr - 1] {
                    break;
                }
                let k = p.nb_subfr - 1 - j;
                let gain: i32 = ctrl.ltp_coef_q14[k * LTP_ORDER..(k + 1) * LTP_ORDER]
                    .iter()
                    .map(|&x| i32::from(x))
                    .sum();
                if gain > best {
                    best = gain;
                    plc.pitch_q8 = ctrl.pitch_l[k] << 8;
                }
            }
            plc.b_q14[LTP_ORDER / 2] = if best < 11469 {
                (smulbb(best, (11469 << 10) / best.max(1)) >> 10) as i16
            } else if best > 15565 {
                (smulbb(best, (15565 << 14) / best) >> 14) as i16
            } else {
                best as i16
            };
        } else {
            plc.pitch_q8 = (p.fs_khz * 18) << 8;
        }
        plc.a_q12[..p.lpc_order].copy_from_slice(&ctrl.pred_coef_q12[1][..p.lpc_order]);
        plc.ltp_scale_q14 = ctrl.ltp_scale_q14 as i16;
        plc.gains_q16
            .copy_from_slice(&ctrl.gains_q16[p.nb_subfr - 2..p.nb_subfr]);
        plc.subframe = self.subframe;
        plc.nb_subfr = p.nb_subfr;
    }

    fn conceal(&mut self, ctrl: &mut DecoderControl, frame: &mut [i16]) {
        let p = &self.params;
        let plc = &mut self.plc;
        let gains = plc.gains_q16.map(|v| v >> 6);
        if p.first_frame_after_reset {
            plc.a_q12.fill(0);
        }
        let mut energies = [(0, 0); 2];
        for k in 0..2 {
            let start = (p.nb_subfr - 2 + k) * self.subframe;
            let mut excitation = [0; MAX_SUBFRAME];
            for i in 0..self.subframe {
                excitation[i] = sat16(smulww(self.exc_q14[start + i], gains[k]) >> 8);
            }
            energies[k] = sum_sqr_shift(&excitation[..self.subframe]);
        }
        let [(e1, s1), (e2, s2)] = energies;
        let end = (plc.nb_subfr - usize::from((e1 >> s2) < (e2 >> s1))) * plc.subframe;
        let random_start = end.saturating_sub(RAND_BUF_SIZE);

        let att = p.loss_cnt.min(1) as usize;
        let voiced = self.prev_signal == TYPE_VOICED;
        let harm = i32::from(HARM_ATT_Q15[att]);
        let mut random_gain = i32::from(if voiced {
            PLC_RAND_ATTENUATE_V_Q15[att]
        } else {
            PLC_RAND_ATTENUATE_UV_Q15[att]
        });
        let a = &mut plc.a_q12[..p.lpc_order];
        bwexpander(a, 64881); // 0.99 Q16
        let mut scale = i32::from(plc.rand_scale_q14);
        if p.loss_cnt == 0 {
            scale = 1 << 14;
            if voiced {
                for &b in &plc.b_q14 {
                    scale -= i32::from(b);
                }
                scale = smulbb(scale.max(3277), i32::from(plc.ltp_scale_q14)) >> 14;
            } else {
                let down = lpc_inverse_pred_gain(a).clamp(1 << 22, 1 << 27) << 3;
                random_gain = smulwb(down, random_gain) >> 14;
            }
        }

        let mem = self.ltp_mem;
        let mut lag = rshift_round(plc.pitch_q8, 8) as usize;
        let start = mem - lag - p.lpc_order - LTP_ORDER / 2;
        let mut residual = [0; MAX_FRAME_LENGTH];
        analysis_filter(&mut residual[start..mem], &self.history[start..mem], a);
        let inverse = inverse32_varq(plc.gains_q16[1], 46).min(i32::MAX >> 1);
        let mut ltp = [0; MAX_FRAME_LENGTH * 2];
        for i in start + p.lpc_order..mem {
            ltp[i] = smulwb(inverse, i32::from(residual[i]));
        }
        let mut at = mem;
        for _ in 0..p.nb_subfr {
            for _ in 0..self.subframe {
                let pred = ltp_prediction(&ltp, at - lag + LTP_ORDER / 2, &plc.b_q14);
                plc.seed = silk_rand(plc.seed);
                let index = ((plc.seed >> 25) as usize) & (RAND_BUF_SIZE - 1);
                ltp[at] = smlawb(pred, self.exc_q14[random_start + index], scale) << 2;
                at += 1;
            }
            for b in &mut plc.b_q14 {
                *b = (smulbb(harm, i32::from(*b)) >> 15) as i16;
            }
            scale = smulbb(scale, random_gain) >> 15;
            plc.pitch_q8 = smlawb(plc.pitch_q8, plc.pitch_q8, 655).min((18 * p.fs_khz) << 8);
            lag = rshift_round(plc.pitch_q8, 8) as usize;
        }
        ltp[mem - MAX_LPC_ORDER..mem].copy_from_slice(&self.lpc_q14);
        for (i, sample) in frame.iter_mut().enumerate() {
            let at = mem + i;
            ltp[at] = synth_sample(&ltp[..at], a, ltp[at]);
            *sample = sat16(rshift_round(smulww(ltp[at], gains[1]), 8));
        }
        self.lpc_q14
            .copy_from_slice(&ltp[mem + self.frame - MAX_LPC_ORDER..mem + self.frame]);
        plc.rand_scale_q14 = scale as i16;
        ctrl.pitch_l.fill(lag as i32);
    }

    pub(super) fn glue(&mut self, frame: &mut [i16]) {
        let plc = &mut self.plc;
        if self.params.loss_cnt != 0 {
            (plc.energy, plc.energy_shift) = sum_sqr_shift(frame);
            plc.last_lost = true;
        } else if plc.last_lost {
            let (mut energy, shift) = sum_sqr_shift(frame);
            if shift > plc.energy_shift {
                plc.energy >>= shift - plc.energy_shift;
            } else {
                energy >>= plc.energy_shift - shift;
            }
            if energy > plc.energy {
                let head = clz32(plc.energy) - 1;
                plc.energy <<= head;
                energy >>= (24 - head).max(0);
                let mut gain = sqrt_approx(plc.energy / energy.max(1)) << 4;
                let slope = ((65536 - gain) / frame.len() as i32) << 2;
                for x in frame {
                    *x = smulwb(gain, i32::from(*x)) as i16;
                    gain += slope;
                    if gain > 65536 {
                        break;
                    }
                }
            }
            plc.last_lost = false;
        }
    }
}
