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
// Ported to Rust from libopus 1.5.2 silk/decode_core.c, silk/LPC_analysis_filter.c.

use super::{macros::*, tables_other::QUANTIZATION_OFFSETS_Q10, *};

pub(super) fn analysis_filter(out: &mut [i16], input: &[i16], a: &[i16]) {
    out[..a.len()].fill(0);
    for i in a.len()..out.len() {
        let mut pred = 0i32;
        for (j, &coef) in a.iter().enumerate() {
            pred = pred.wrapping_add(i32::from(input[i - 1 - j]) * i32::from(coef));
        }
        let residual = (i32::from(input[i]) << 12).wrapping_sub(pred);
        out[i] = sat16(rshift_round(residual, 12));
    }
}

// The synthesis loop is shared by decode_core, PLC and CNG. The initial
// half order compensates the downward bias of each truncated SMLAWB.
pub(super) fn synth_sample(history: &[i32], a: &[i16], exc: i32) -> i32 {
    let mut pred = (a.len() / 2) as i32;
    for (j, &coef) in a.iter().enumerate() {
        pred = smlawb(pred, history[history.len() - 1 - j], i32::from(coef));
    }
    exc.saturating_add(pred.clamp(i32::MIN >> 4, i32::MAX >> 4) << 4)
}

pub(super) fn ltp_prediction(history: &[i32], at: usize, b: &[i16]) -> i32 {
    let mut pred = 2;
    for (j, &coef) in b.iter().enumerate() {
        pred = smlawb(pred, history[at - j], i32::from(coef));
    }
    pred
}

impl Channel {
    pub(super) fn core(&mut self, ctrl: &mut DecoderControl, out: &mut [i16], pulses: &[i16]) {
        let p = &self.params;
        let ix = &p.indices;
        let offset = i32::from(
            QUANTIZATION_OFFSETS_Q10[ix.signal_type as usize >> 1][ix.quant_offset_type as usize],
        );
        let mut seed = i32::from(ix.seed);
        for (exc, &pulse) in self.exc_q14[..self.frame].iter_mut().zip(pulses) {
            seed = silk_rand(seed);
            let pulse = i32::from(pulse);
            let value = (pulse << 14) - pulse.signum() * (80 << 4) + (offset << 4);
            *exc = if seed < 0 { -value } else { value };
            seed = seed.wrapping_add(pulse);
        }

        let mut ltp = [0; MAX_FRAME_LENGTH];
        let mut ltp_q15 = [0; 2 * MAX_FRAME_LENGTH];
        let mut lpc = [0; MAX_LPC_ORDER + MAX_SUBFRAME];
        lpc[..MAX_LPC_ORDER].copy_from_slice(&self.lpc_q14);
        let mut write = self.ltp_mem;
        for k in 0..p.nb_subfr {
            let base = k * self.subframe;
            let a = &ctrl.pred_coef_q12[k >> 1][..p.lpc_order];
            let b = &mut ctrl.ltp_coef_q14[k * LTP_ORDER..(k + 1) * LTP_ORDER];
            let gain = ctrl.gains_q16[k];
            let mut inverse = inverse32_varq(gain, 47);
            let mut adjustment = 65536;
            if gain != self.prev_gain_q16 {
                adjustment = div32_varq(self.prev_gain_q16, gain, 16);
                for x in &mut lpc[..MAX_LPC_ORDER] {
                    *x = smulww(adjustment, *x);
                }
            }
            self.prev_gain_q16 = gain;
            let mut voiced = ix.signal_type == TYPE_VOICED;
            if p.loss_cnt != 0 && self.prev_signal == TYPE_VOICED && !voiced && k < MAX_NB_SUBFR / 2
            {
                b.fill(0);
                b[LTP_ORDER / 2] = 4096;
                voiced = true;
                ctrl.pitch_l[k] = self.lag_prev;
            }
            let lag = ctrl.pitch_l[k] as usize;
            if voiced {
                let count = lag + LTP_ORDER / 2;
                if k == 0 || (k == 2 && ix.nlsf_interp_coef_q2 < 4) {
                    let start = self.ltp_mem - count - p.lpc_order;
                    if k == 2 {
                        self.history[self.ltp_mem..self.ltp_mem + base]
                            .copy_from_slice(&out[..base]);
                    }
                    analysis_filter(
                        &mut ltp[start..self.ltp_mem],
                        &self.history[start + base..self.ltp_mem + base],
                        a,
                    );
                    if k == 0 {
                        inverse = smulwb(inverse, ctrl.ltp_scale_q14) << 2;
                    }
                    for j in 0..count {
                        ltp_q15[write - count + j] =
                            smulwb(inverse, i32::from(ltp[self.ltp_mem - count + j]));
                    }
                } else if adjustment != 65536 {
                    for x in &mut ltp_q15[write - count..write] {
                        *x = smulww(adjustment, *x);
                    }
                }
            }
            for i in 0..self.subframe {
                let mut residual = self.exc_q14[base + i];
                if voiced {
                    let pred = ltp_prediction(&ltp_q15, write - lag + LTP_ORDER / 2, b);
                    residual += pred << 1;
                    ltp_q15[write] = residual << 1;
                    write += 1;
                }
                let at = MAX_LPC_ORDER + i;
                lpc[at] = synth_sample(&lpc[..at], a, residual);
                out[base + i] = sat16(rshift_round(smulww(lpc[at], gain >> 6), 8));
            }
            lpc.copy_within(self.subframe..self.subframe + MAX_LPC_ORDER, 0);
        }
        self.lpc_q14.copy_from_slice(&lpc[..MAX_LPC_ORDER]);
    }
}
