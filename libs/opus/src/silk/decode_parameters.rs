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
// Ported to Rust from libopus 1.5.2 silk/decode_parameters.c.

use super::{
    bwexpander::bwexpander, decode_pitch::decode_pitch, gain_quant::gains_dequant, nlsf2a::nlsf2a,
    nlsf_decode::nlsf_decode, tables_ltp::LTP_VQ_PTRS_Q7, tables_other::LTPSCALES_TABLE_Q14,
    ChannelState, DecoderControl, BWE_AFTER_LOSS_Q16, CODE_CONDITIONALLY, LTP_ORDER, MAX_LPC_ORDER,
    TYPE_VOICED,
};

pub(super) fn decode_parameters(
    state: &mut ChannelState,
    ctrl: &mut DecoderControl,
    cond_coding: i32,
) {
    let n = state.nb_subfr;
    let d = state.lpc_order;
    let ix = &mut state.indices;
    gains_dequant(
        &mut ctrl.gains_q16[..n],
        &ix.gains_indices,
        &mut state.last_gain_index,
        cond_coding == CODE_CONDITIONALLY,
    );

    let mut nlsf = [0; MAX_LPC_ORDER];
    nlsf_decode(&mut nlsf[..d], &ix.nlsf_indices, state.nlsf_cb);
    let [first, second] = &mut ctrl.pred_coef_q12;
    nlsf2a(&mut second[..d], &nlsf[..d]);
    if state.first_frame_after_reset {
        ix.nlsf_interp_coef_q2 = 4;
    }
    if ix.nlsf_interp_coef_q2 < 4 {
        let mut interpolated = [0; MAX_LPC_ORDER];
        for i in 0..d {
            let prev = i32::from(state.prev_nlsf_q15[i]);
            let diff = i32::from(nlsf[i]) - prev;
            interpolated[i] = (prev + ((i32::from(ix.nlsf_interp_coef_q2) * diff) >> 2)) as i16;
        }
        nlsf2a(&mut first[..d], &interpolated[..d]);
    } else {
        first[..d].copy_from_slice(&second[..d]);
    }
    state.prev_nlsf_q15[..d].copy_from_slice(&nlsf[..d]);
    if state.loss_cnt != 0 {
        bwexpander(&mut first[..d], BWE_AFTER_LOSS_Q16);
        bwexpander(&mut second[..d], BWE_AFTER_LOSS_Q16);
    }

    if ix.signal_type == TYPE_VOICED {
        decode_pitch(
            ix.lag_index,
            ix.contour_index,
            &mut ctrl.pitch_l[..n],
            state.fs_khz,
        );
        let book = LTP_VQ_PTRS_Q7[ix.per_index as usize];
        for (k, taps) in ctrl.ltp_coef_q14[..n * LTP_ORDER]
            .chunks_exact_mut(LTP_ORDER)
            .enumerate()
        {
            for (tap, &coef) in taps.iter_mut().zip(&book[ix.ltp_index[k] as usize]) {
                *tap = i16::from(coef) << 7;
            }
        }
        ctrl.ltp_scale_q14 = i32::from(LTPSCALES_TABLE_Q14[ix.ltp_scale_index as usize]);
    } else {
        ctrl.pitch_l[..n].fill(0);
        ctrl.ltp_coef_q14[..n * LTP_ORDER].fill(0);
        ix.per_index = 0;
        ctrl.ltp_scale_q14 = 0;
    }
}

#[test]
fn conditional_pitch_uses_the_preceding_voiced_frame() {
    use super::{
        decode_indices::decode_indices, tables_gain::*, tables_ltp::*,
        tables_nlsf_cb_nb_mb::NLSF_CB_NB_MB, tables_other::*, tables_pitch_lag::*, SideInfoIndices,
        CODE_INDEPENDENTLY,
    };
    use crate::range::{RangeDecoder, RangeEncoder};

    // Three side-information records share a range stream: LBRR voiced, VAD
    // voiced with a delta lag, then inactive. Book zero uses residual CDF zero
    // for every NB coefficient.
    let cb = &NLSF_CB_NB_MB;
    let mut bytes = [0; 96];
    let mut enc = RangeEncoder::new(&mut bytes);
    let mut ranges = [0; 3];
    for (frame, range) in ranges.iter_mut().enumerate() {
        let voiced = frame < 2;
        let conditional = frame == 1;
        if voiced {
            enc.icdf(2, &TYPE_OFFSET_VAD_ICDF, 8);
        } else {
            enc.icdf(1, &TYPE_OFFSET_NO_VAD_ICDF, 8);
        }
        if conditional {
            enc.icdf(4, &DELTA_GAIN_ICDF, 8);
        } else {
            enc.icdf(2, &GAIN_ICDF[if voiced { 2 } else { 0 }], 8);
            enc.icdf(3, &UNIFORM8_ICDF, 8);
        }
        for _ in 1..4 {
            enc.icdf(4, &DELTA_GAIN_ICDF, 8);
        }
        enc.icdf(0, &cb.cb1_icdf[if voiced { 32 } else { 0 }..], 8);
        for _ in 0..10 {
            enc.icdf(4, cb.ec_icdf, 8);
        }
        enc.icdf(2, &NLSF_INTERPOLATION_FACTOR_ICDF, 8);
        if voiced {
            if conditional {
                enc.icdf(11, &PITCH_DELTA_ICDF, 8); // +2 samples
            } else {
                enc.icdf(3, &PITCH_LAG_ICDF, 8);
                enc.icdf(1, &UNIFORM4_ICDF, 8); // absolute index 13
            }
            enc.icdf(0, &PITCH_CONTOUR_NB_ICDF, 8);
            enc.icdf(0, &LTP_PER_INDEX_ICDF, 8);
            for _ in 0..4 {
                enc.icdf(0, &LTP_GAIN_ICDF_0, 8);
            }
            if !conditional {
                enc.icdf(2, &LTPSCALE_ICDF, 8);
            }
        }
        enc.icdf(frame, &UNIFORM4_ICDF, 8);
        *range = enc.rng();
    }
    enc.done();
    assert!(!enc.error());

    let mut state = ChannelState {
        last_gain_index: 0,
        fs_khz: 8,
        nb_subfr: 4,
        lpc_order: 10,
        prev_nlsf_q15: [0; MAX_LPC_ORDER],
        first_frame_after_reset: true,
        pitch_lag_low_bits_icdf: &UNIFORM4_ICDF,
        pitch_contour_icdf: &PITCH_CONTOUR_NB_ICDF,
        ec_prev_signal_type: 0,
        ec_prev_lag_index: 0,
        vad_flags: [false, true, false],
        nlsf_cb: cb,
        indices: SideInfoIndices::default(),
        loss_cnt: 0,
    };
    let mut dec = RangeDecoder::new(&bytes);
    let mut ctrl = DecoderControl::default();
    for (frame, range) in ranges.into_iter().enumerate() {
        let coding = if frame == 1 {
            CODE_CONDITIONALLY
        } else {
            CODE_INDEPENDENTLY
        };
        decode_indices(&mut state, &mut dec, frame, frame == 0, coding);
        assert_eq!(dec.rng(), range, "entropy boundary after side info {frame}");
        assert_eq!(state.indices.seed, frame as i8);
        state.loss_cnt = i32::from(frame == 2);
        decode_parameters(&mut state, &mut ctrl, coding);
        assert_eq!(
            state.indices.nlsf_interp_coef_q2,
            if frame == 0 { 4 } else { 2 }
        );
        assert_eq!(state.last_gain_index, 19);
        assert_eq!(ctrl.pitch_l, [[29; 4], [31; 4], [0; 4]][frame]);
        assert_eq!(ctrl.ltp_scale_q14, [8192, 15565, 0][frame]);
        if frame == 2 {
            assert_eq!(ctrl.ltp_coef_q14, [0; 20]);
        } else {
            assert_eq!(&ctrl.ltp_coef_q14[..5], &[512, 768, 3072, 896, 640]);
        }
        state.first_frame_after_reset = false;
    }
}
