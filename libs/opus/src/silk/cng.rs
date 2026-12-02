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
// Ported to Rust from libopus 1.5.2 silk/CNG.c.

use super::{decode_core::synth_sample, macros::*, nlsf2a::nlsf2a, *};

pub(super) struct Cng {
    exc_q14: [i32; MAX_FRAME_LENGTH],
    nlsf_q15: [i16; MAX_LPC_ORDER],
    synth: [i32; MAX_LPC_ORDER],
    gain_q16: i32,
    seed: i32,
    fs_khz: i32,
}

impl Cng {
    pub(super) fn new() -> Self {
        Self {
            exc_q14: [0; MAX_FRAME_LENGTH],
            nlsf_q15: [0; MAX_LPC_ORDER],
            synth: [0; MAX_LPC_ORDER],
            gain_q16: 0,
            seed: 3176576,
            fs_khz: 0,
        }
    }

    fn reset(&mut self, order: usize) {
        let step = 32767 / (order + 1);
        for i in 0..order {
            self.nlsf_q15[i] = ((i + 1) * step) as i16;
        }
        self.gain_q16 = 0;
        self.seed = 3176576;
    }

    fn excitation(&mut self, dst: &mut [i32]) {
        let mut mask = 255;
        while mask > dst.len() {
            mask >>= 1;
        }
        for x in dst {
            self.seed = silk_rand(self.seed);
            *x = self.exc_q14[((self.seed >> 24) as usize) & mask];
        }
    }
}

impl Channel {
    pub(super) fn comfort_noise(&mut self, ctrl: &DecoderControl, frame: &mut [i16]) {
        let p = &self.params;
        let cng = &mut self.cng;
        if p.fs_khz != cng.fs_khz {
            cng.reset(p.lpc_order);
            cng.fs_khz = p.fs_khz;
        }
        if p.loss_cnt == 0 && self.prev_signal == 0 {
            for i in 0..p.lpc_order {
                let prev = i32::from(cng.nlsf_q15[i]);
                cng.nlsf_q15[i] = smlawb(prev, i32::from(p.prev_nlsf_q15[i]) - prev, 16348) as i16;
            }
            let mut best = 0;
            for k in 1..p.nb_subfr {
                if ctrl.gains_q16[k] > ctrl.gains_q16[best] {
                    best = k;
                }
            }
            let len = self.subframe;
            cng.exc_q14.copy_within(0..(p.nb_subfr - 1) * len, len);
            cng.exc_q14[..len].copy_from_slice(&self.exc_q14[best * len..(best + 1) * len]);
            for &gain in &ctrl.gains_q16[..p.nb_subfr] {
                cng.gain_q16 = smlawb(cng.gain_q16, gain - cng.gain_q16, 4634);
                if smulww(cng.gain_q16, 46396) > gain {
                    cng.gain_q16 = gain;
                }
            }
        }
        if p.loss_cnt == 0 {
            cng.synth[..p.lpc_order].fill(0);
            return;
        }

        let plc_gain = smulww(i32::from(self.plc.rand_scale_q14), self.plc.gains_q16[1]);
        let gain_q16 = if plc_gain >= (1 << 21) || cng.gain_q16 > (1 << 23) {
            let energy = (cng.gain_q16 >> 16).pow(2) - ((plc_gain >> 16).pow(2) << 5);
            sqrt_approx(energy) << 16
        } else {
            let energy = smulww(cng.gain_q16, cng.gain_q16) - (smulww(plc_gain, plc_gain) << 5);
            sqrt_approx(energy) << 8
        };
        let mut signal = [0; MAX_LPC_ORDER + MAX_FRAME_LENGTH];
        cng.excitation(&mut signal[MAX_LPC_ORDER..MAX_LPC_ORDER + self.frame]);
        let mut a = [0; MAX_LPC_ORDER];
        nlsf2a(&mut a[..p.lpc_order], &cng.nlsf_q15[..p.lpc_order]);
        signal[..MAX_LPC_ORDER].copy_from_slice(&cng.synth);
        for (i, x) in frame.iter_mut().enumerate() {
            let at = MAX_LPC_ORDER + i;
            signal[at] = synth_sample(&signal[..at], &a[..p.lpc_order], signal[at]);
            *x = add_sat16(
                *x,
                sat16(rshift_round(smulww(signal[at], gain_q16 >> 6), 8)),
            );
        }
        cng.synth
            .copy_from_slice(&signal[self.frame..self.frame + MAX_LPC_ORDER]);
    }
}
