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
// Ported to Rust from libopus 1.5.2 silk/stereo_decode_pred.c, silk/stereo_MS_to_LR.c.

use super::{macros::*, tables_other::*};
use crate::range::RangeDecoder;

pub(super) fn decode_pred(dec: &mut RangeDecoder<'_>) -> [i32; 2] {
    let joint = dec.icdf(&STEREO_PRED_JOINT_ICDF, 8);
    let mut pred = [0; 2];
    for (i, coarse) in [joint / 5, joint % 5].into_iter().enumerate() {
        let index = 3 * coarse + dec.icdf(&UNIFORM3_ICDF, 8);
        let sub = dec.icdf(&UNIFORM5_ICDF, 8) as i32;
        let low = i32::from(STEREO_PRED_QUANT_Q13[index]);
        let step = smulwb(i32::from(STEREO_PRED_QUANT_Q13[index + 1]) - low, 6554);
        pred[i] = low + step * (2 * sub + 1);
    }
    pred[0] -= pred[1];
    pred
}

pub(super) fn decode_mid_only(dec: &mut RangeDecoder<'_>) -> bool {
    dec.icdf(&STEREO_ONLY_CODE_MID_ICDF, 8) != 0
}

#[derive(Default)]
pub(super) struct Stereo {
    pub(super) pred: [i32; 2],
    pub(super) mid: [i16; 2],
    pub(super) side: [i16; 2],
}

impl Stereo {
    pub(super) fn unmix(
        &mut self,
        mid: &mut [i16],
        side: &mut [i16],
        pred: [i32; 2],
        fs_khz: usize,
    ) {
        let n = mid.len() - 2;
        mid[..2].copy_from_slice(&self.mid);
        side[..2].copy_from_slice(&self.side);
        self.mid.copy_from_slice(&mid[n..]);
        self.side.copy_from_slice(&side[n..]);
        let interp = 8 * fs_khz;
        let denom = 65536 / interp as i32;
        let mut current = self.pred;
        let delta = [0, 1].map(|j| rshift_round(smulbb(pred[j] - current[j], denom), 16));
        for i in 0..n {
            if i < interp {
                current[0] += delta[0];
                current[1] += delta[1];
            } else {
                current = pred;
            }
            let center = i32::from(mid[i + 1]);
            let sum = (i32::from(mid[i]) + 2 * center + i32::from(mid[i + 2])) << 9;
            let estimate = smlawb(i32::from(side[i + 1]) << 8, sum, current[0]);
            side[i + 1] = sat16(rshift_round(smlawb(estimate, center << 11, current[1]), 8));
        }
        self.pred = pred;
        for i in 1..=n {
            let (m, s) = (mid[i], side[i]);
            mid[i] = m.saturating_add(s);
            side[i] = m.saturating_sub(s);
        }
    }
}
