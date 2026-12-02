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
// Ported to Rust from libopus 1.5.2 silk/gain_quant.c.

use super::{
    log2lin::log2lin, macros::smulwb, MAX_DELTA_GAIN_QUANT, MAX_QGAIN_DB, MIN_DELTA_GAIN_QUANT,
    MIN_QGAIN_DB, N_LEVELS_QGAIN,
};

const OFFSET: i32 = MIN_QGAIN_DB * 128 / 6 + 16 * 128;
const INV_SCALE_Q16: i32 = 65536 * ((MAX_QGAIN_DB - MIN_QGAIN_DB) * 128 / 6) / (N_LEVELS_QGAIN - 1);

pub(super) fn gains_dequant(
    gain_q16: &mut [i32],
    indices: &[i8],
    prev: &mut i8,
    conditional: bool,
) {
    for (k, gain) in gain_q16.iter_mut().enumerate() {
        let old = i32::from(*prev);
        let index = i32::from(indices[k]);
        let next = if k == 0 && !conditional {
            index.max(old - 16)
        } else {
            let delta = index + MIN_DELTA_GAIN_QUANT;
            let threshold = 2 * MAX_DELTA_GAIN_QUANT - N_LEVELS_QGAIN + old;
            old + if delta > threshold {
                2 * delta - threshold
            } else {
                delta
            }
        };
        *prev = (next as i8).clamp(0, (N_LEVELS_QGAIN - 1) as i8);
        *gain = log2lin((smulwb(INV_SCALE_Q16, i32::from(*prev)) + OFFSET).min(3967));
    }
}

#[test]
fn gains_dequant_rises_with_the_index() {
    let mut last = 0;
    for index in 0..N_LEVELS_QGAIN as i8 {
        let mut gain = [0];
        let mut prev = 0;
        gains_dequant(&mut gain, &[index], &mut prev, false);
        assert!(gain[0] > last, "gain at index {index}");
        assert_eq!(prev, index);
        last = gain[0];
    }
    let mut prev = 48;
    let mut gain = [0; 4];
    gains_dequant(&mut gain, &[0, 0, 4, 40], &mut prev, false);
    assert!(gain[0] > gain[1]);
    assert_eq!(gain[1], gain[2]);
    assert!(gain[3] > gain[0]);
    assert_eq!(prev, 63);
}
