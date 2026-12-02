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
// Ported to Rust from libopus 1.5.2 silk/decode_indices.c.

use super::{
    nlsf_unpack::nlsf_unpack, tables_gain::*, tables_ltp::*, tables_other::*, tables_pitch_lag::*,
    ChannelState, CODE_CONDITIONALLY, CODE_INDEPENDENTLY, MAX_LPC_ORDER, MAX_NB_SUBFR,
    NLSF_QUANT_MAX_AMPLITUDE, TYPE_VOICED,
};
use crate::range::RangeDecoder;

pub(super) fn decode_indices(
    state: &mut ChannelState,
    dec: &mut RangeDecoder<'_>,
    frame_index: usize,
    decode_lbrr: bool,
    cond_coding: i32,
) {
    let indices = &mut state.indices;
    let symbol = if decode_lbrr || state.vad_flags[frame_index] {
        dec.icdf(&TYPE_OFFSET_VAD_ICDF, 8) + 2
    } else {
        dec.icdf(&TYPE_OFFSET_NO_VAD_ICDF, 8)
    };
    indices.signal_type = (symbol >> 1) as i8;
    indices.quant_offset_type = (symbol & 1) as i8;

    indices.gains_indices[0] = if cond_coding == CODE_CONDITIONALLY {
        dec.icdf(&DELTA_GAIN_ICDF, 8) as i8
    } else {
        let msb = dec.icdf(&GAIN_ICDF[indices.signal_type as usize], 8);
        ((msb << 3) + dec.icdf(&UNIFORM8_ICDF, 8)) as i8
    };
    for gain in &mut indices.gains_indices[1..state.nb_subfr] {
        *gain = dec.icdf(&DELTA_GAIN_ICDF, 8) as i8;
    }
    let cb = state.nlsf_cb;
    let start = (indices.signal_type as usize >> 1) * cb.n_vectors as usize;
    let first = dec.icdf(&cb.cb1_icdf[start..], 8);
    indices.nlsf_indices[0] = first as i8;
    let mut ec_ix = [0; MAX_LPC_ORDER];
    let mut pred = [0; MAX_LPC_ORDER];
    nlsf_unpack(cb, first, &mut ec_ix, &mut pred);
    debug_assert_eq!(cb.order as usize, state.lpc_order);
    for (i, &offset) in ec_ix[..state.lpc_order].iter().enumerate() {
        let mut ix = dec.icdf(&cb.ec_icdf[offset as usize..], 8) as i32;
        if ix == 0 {
            ix -= dec.icdf(&NLSF_EXT_ICDF, 8) as i32;
        } else if ix == 2 * NLSF_QUANT_MAX_AMPLITUDE {
            ix += dec.icdf(&NLSF_EXT_ICDF, 8) as i32;
        }
        indices.nlsf_indices[i + 1] = (ix - NLSF_QUANT_MAX_AMPLITUDE) as i8;
    }
    indices.nlsf_interp_coef_q2 = if state.nb_subfr == MAX_NB_SUBFR {
        dec.icdf(&NLSF_INTERPOLATION_FACTOR_ICDF, 8) as i8
    } else {
        4
    };

    if indices.signal_type == TYPE_VOICED {
        let delta = if cond_coding == CODE_CONDITIONALLY
            && state.ec_prev_signal_type == i32::from(TYPE_VOICED)
        {
            dec.icdf(&PITCH_DELTA_ICDF, 8) as i32
        } else {
            0
        };
        indices.lag_index = if delta > 0 {
            (i32::from(state.ec_prev_lag_index) + delta - 9) as i16
        } else {
            let high = dec.icdf(&PITCH_LAG_ICDF, 8) as i32;
            (high * (state.fs_khz >> 1) + dec.icdf(state.pitch_lag_low_bits_icdf, 8) as i32) as i16
        };
        state.ec_prev_lag_index = indices.lag_index;
        indices.contour_index = dec.icdf(state.pitch_contour_icdf, 8) as i8;
        indices.per_index = dec.icdf(&LTP_PER_INDEX_ICDF, 8) as i8;
        for ix in &mut indices.ltp_index[..state.nb_subfr] {
            *ix = dec.icdf(LTP_GAIN_ICDF_PTRS[indices.per_index as usize], 8) as i8;
        }
        indices.ltp_scale_index = if cond_coding == CODE_INDEPENDENTLY {
            dec.icdf(&LTPSCALE_ICDF, 8) as i8
        } else {
            0
        };
    }
    state.ec_prev_signal_type = i32::from(indices.signal_type);
    indices.seed = dec.icdf(&UNIFORM4_ICDF, 8) as i8;
}
