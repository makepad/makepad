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
// Ported to Rust from libopus 1.5.2 silk/decode_frame.c, silk/decoder_set_fs.c, silk/init_decoder.c.

use super::{
    decode_indices::decode_indices, decode_parameters::decode_parameters,
    decode_pulses::decode_pulses, tables_nlsf_cb_nb_mb::NLSF_CB_NB_MB,
    tables_nlsf_cb_wb::NLSF_CB_WB, tables_other::*, tables_pitch_lag::*, *,
};
use crate::range::RangeDecoder;

impl Channel {
    pub(super) fn new() -> Self {
        let mut plc = plc::Plc::default();
        plc.reset(0);
        Self {
            params: ChannelState {
                last_gain_index: 0,
                fs_khz: 0,
                nb_subfr: 0,
                lpc_order: 0,
                prev_nlsf_q15: [0; MAX_LPC_ORDER],
                first_frame_after_reset: true,
                pitch_lag_low_bits_icdf: &[],
                pitch_contour_icdf: &[],
                ec_prev_signal_type: 0,
                ec_prev_lag_index: 0,
                vad_flags: [false; MAX_FRAMES_PER_PACKET],
                nlsf_cb: &NLSF_CB_NB_MB,
                indices: SideInfoIndices::default(),
                loss_cnt: 0,
            },
            prev_gain_q16: 65536,
            exc_q14: [0; MAX_FRAME_LENGTH],
            lpc_q14: [0; MAX_LPC_ORDER],
            history: [0; MAX_FRAME_LENGTH + 2 * MAX_SUBFRAME],
            lag_prev: 0,
            prev_signal: 0,
            subframe: 0,
            frame: 0,
            ltp_mem: 0,
            decoded: 0,
            frames_per_packet: 0,
            lbrr: [false; MAX_FRAMES_PER_PACKET],
            resampler: resampler::Resampler::default(),
            plc,
            cng: cng::Cng::new(),
        }
    }

    pub(super) fn reset_prediction(&mut self) {
        self.history.fill(0);
        self.lpc_q14.fill(0);
        self.lag_prev = 100;
        self.params.last_gain_index = 10;
        self.prev_signal = 0;
        self.params.first_frame_after_reset = true;
    }

    pub(super) fn set_fs(&mut self, khz: usize) {
        self.subframe = 5 * khz;
        let frame = self.params.nb_subfr * self.subframe;
        if self.params.fs_khz == khz as i32 && self.frame == frame {
            return;
        }
        self.params.pitch_contour_icdf = match (khz == 8, self.params.nb_subfr == MAX_NB_SUBFR) {
            (true, true) => &PITCH_CONTOUR_NB_ICDF,
            (true, false) => &PITCH_CONTOUR_10_MS_NB_ICDF,
            (false, true) => &PITCH_CONTOUR_ICDF,
            (false, false) => &PITCH_CONTOUR_10_MS_ICDF,
        };
        if self.params.fs_khz != khz as i32 {
            self.resampler = resampler::Resampler::new(khz);
            self.ltp_mem = 20 * khz;
            self.params.lpc_order = if khz == 16 { 16 } else { 10 };
            self.params.nlsf_cb = if khz == 16 {
                &NLSF_CB_WB
            } else {
                &NLSF_CB_NB_MB
            };
            self.params.pitch_lag_low_bits_icdf = match khz {
                8 => &UNIFORM4_ICDF,
                12 => &UNIFORM6_ICDF,
                16 => &UNIFORM8_ICDF,
                _ => unreachable!(),
            };
            self.reset_prediction();
        }
        self.params.fs_khz = khz as i32;
        self.frame = frame;
    }

    pub(super) fn indices_and_pulses(
        &mut self,
        dec: &mut RangeDecoder<'_>,
        index: usize,
        lbrr: bool,
        coding: i32,
        pulses: &mut [i16],
    ) {
        decode_indices(&mut self.params, dec, index, lbrr, coding);
        let ix = &self.params.indices;
        decode_pulses(
            dec,
            pulses,
            ix.signal_type,
            ix.quant_offset_type,
            self.frame,
        );
    }

    pub(super) fn decode_frame(
        &mut self,
        dec: &mut RangeDecoder<'_>,
        lost: LostFlag,
        coding: i32,
        out: &mut [i16],
    ) {
        let mut ctrl = DecoderControl::default();
        let good = lost == LostFlag::Good || (lost == LostFlag::Lbrr && self.lbrr[self.decoded]);
        if good {
            let mut pulses = [0; MAX_FRAME_LENGTH];
            self.indices_and_pulses(
                dec,
                self.decoded,
                lost == LostFlag::Lbrr,
                coding,
                &mut pulses,
            );
            decode_parameters(&mut self.params, &mut ctrl, coding);
            self.core(&mut ctrl, out, &pulses);
        } else {
            self.plc(&mut ctrl, out, true);
        }
        self.history.copy_within(self.frame..self.ltp_mem, 0);
        self.history[self.ltp_mem - self.frame..self.ltp_mem].copy_from_slice(out);
        if good {
            self.plc(&mut ctrl, out, false);
            self.params.loss_cnt = 0;
            self.prev_signal = self.params.indices.signal_type;
            self.params.first_frame_after_reset = false;
        }
        self.comfort_noise(&ctrl, out);
        self.glue(out);
        self.lag_prev = ctrl.pitch_l[self.params.nb_subfr - 1];
    }
}
