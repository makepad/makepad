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
// Ported to Rust from libopus 1.5.2 silk/NLSF_decode.c.

use super::{
    macros::{smlawb, smulbb},
    nlsf_stabilize::nlsf_stabilize,
    nlsf_unpack::nlsf_unpack,
    NlsfCodebook, MAX_LPC_ORDER, NLSF_QUANT_LEVEL_ADJ_Q10,
};

fn residual_dequant(output: &mut [i16], indices: &[i8], pred_q8: &[u8], step_q16: i16) {
    let mut out_q10 = 0;
    for i in (0..output.len()).rev() {
        let prediction = smulbb(out_q10, i32::from(pred_q8[i])) >> 8;
        let level = i32::from(indices[i]) << 10;
        let adjusted = level - level.signum() * NLSF_QUANT_LEVEL_ADJ_Q10;
        out_q10 = smlawb(prediction, adjusted, i32::from(step_q16));
        output[i] = out_q10 as i16;
    }
}

pub(super) fn nlsf_decode(nlsf: &mut [i16], indices: &[i8], cb: &NlsfCodebook) {
    let order = cb.order as usize;
    let first = indices[0] as usize;
    let mut pred = [0; MAX_LPC_ORDER];
    let mut ec_ix = [0; MAX_LPC_ORDER];
    let mut res = [0; MAX_LPC_ORDER];
    nlsf_unpack(cb, first, &mut ec_ix, &mut pred);
    residual_dequant(
        &mut res[..order],
        &indices[1..],
        &pred,
        cb.quant_step_size_q16,
    );
    for i in 0..order {
        let pos = first * order + i;
        let correction = (i32::from(res[i]) << 14) / i32::from(cb.cb1_wght_q9[pos]);
        nlsf[i] = (correction + (i32::from(cb.cb1_nlsf_q8[pos]) << 7)).clamp(0, 32767) as i16;
    }
    nlsf_stabilize(&mut nlsf[..order], cb.delta_min_q15);
}
