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
// Ported to Rust from libopus 1.5.2 silk/define.h, silk/structs.h, silk/SigProc_FIX.h, silk/pitch_est_defines.h, silk/control.h, silk/dec_API.c.

mod bwexpander;
mod bwexpander_32;
mod code_signs;
mod cng;
mod dec_api;
mod decode_core;
mod decode_frame;
mod decode_indices;
mod decode_parameters;
mod decode_pitch;
mod decode_pulses;
mod gain_quant;
mod log2lin;
mod lpc_fit;
mod lpc_inv_pred_gain;
mod macros;
mod nlsf2a;
mod nlsf_decode;
mod nlsf_stabilize;
mod nlsf_unpack;
mod pitch_est_tables;
mod plc;
mod resampler;
mod resampler_rom;
mod stereo;
#[cfg(test)]
mod decoder_tests;
mod shell_coder;
mod sort;
mod table_lsf_cos;
mod tables_gain;
mod tables_ltp;
mod tables_nlsf_cb_nb_mb;
mod tables_nlsf_cb_wb;
mod tables_other;
mod tables_pitch_lag;
mod tables_pulses_per_block;


/// Decoder fields of silk_NLSF_CB_struct. The two codebooks live in static storage.
pub(crate) struct NlsfCodebook {
    pub n_vectors: i16,
    pub order: i16,
    pub quant_step_size_q16: i16,
    pub cb1_nlsf_q8: &'static [u8],
    pub cb1_wght_q9: &'static [i16],
    pub cb1_icdf: &'static [u8],
    pub pred_q8: &'static [u8],
    pub ec_sel: &'static [u8],
    pub ec_icdf: &'static [u8],
    pub delta_min_q15: &'static [i16],
}

const MAX_NB_SUBFR: usize = 4;
const MAX_FRAMES_PER_PACKET: usize = 3;
const MAX_LPC_ORDER: usize = 16;
const SILK_MAX_ORDER_LPC: usize = 24;
const MAX_LPC_STABILIZE_ITERATIONS: i32 = 16;
const MIN_INV_GAIN_Q30: i32 = 107374; // SILK_FIX_CONST(1 / MAX_PREDICTION_POWER_GAIN, 30)
const MAX_FRAME_LENGTH: usize = 5 * MAX_NB_SUBFR * 16;
const SHELL_CODEC_FRAME_LENGTH: usize = 16;
const MAX_NB_SHELL_BLOCKS: usize = MAX_FRAME_LENGTH / SHELL_CODEC_FRAME_LENGTH;
const SILK_MAX_PULSES: usize = 16;
const N_RATE_LEVELS: usize = 10;
const NLSF_QUANT_MAX_AMPLITUDE: i32 = 4;
const NLSF_QUANT_LEVEL_ADJ_Q10: i32 = 102;
const BWE_AFTER_LOSS_Q16: i32 = 63570;
const LTP_ORDER: usize = 5;
const TYPE_VOICED: i8 = 2;
const CODE_INDEPENDENTLY: i32 = 0;
const CODE_CONDITIONALLY: i32 = 2;
const N_LEVELS_QGAIN: i32 = 64;
const MAX_DELTA_GAIN_QUANT: i32 = 36;
const MIN_DELTA_GAIN_QUANT: i32 = -4;
const MIN_QGAIN_DB: i32 = 2;
const MAX_QGAIN_DB: i32 = 88;
const PE_MIN_LAG_MS: i32 = 2;
const PE_MAX_LAG_MS: i32 = 18;

#[derive(Default)]
pub(crate) struct SideInfoIndices {
    gains_indices: [i8; MAX_NB_SUBFR],
    ltp_index: [i8; MAX_NB_SUBFR],
    nlsf_indices: [i8; MAX_LPC_ORDER + 1],
    lag_index: i16,
    contour_index: i8,
    signal_type: i8,
    quant_offset_type: i8,
    nlsf_interp_coef_q2: i8,
    per_index: i8,
    ltp_scale_index: i8,
    seed: i8,
}

pub(crate) struct ChannelState {
    last_gain_index: i8,
    fs_khz: i32,
    nb_subfr: usize,
    lpc_order: usize,
    prev_nlsf_q15: [i16; MAX_LPC_ORDER],
    first_frame_after_reset: bool,
    pitch_lag_low_bits_icdf: &'static [u8],
    pitch_contour_icdf: &'static [u8],
    ec_prev_signal_type: i32,
    ec_prev_lag_index: i16,
    vad_flags: [bool; MAX_FRAMES_PER_PACKET],
    nlsf_cb: &'static NlsfCodebook,
    indices: SideInfoIndices,
    loss_cnt: i32,
}

const MAX_SUBFRAME: usize = 5 * 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LostFlag {
    Good = 0,
    Lost = 1,
    Lbrr = 2,
}

/// Decoder controls for the fixed 48 kHz output rate.
pub(crate) struct DecControl {
    pub channels_api: usize,
    pub channels_internal: usize,
    pub internal_rate: u32,
    pub payload_ms: u32,
    /// Pitch period in 48 kHz samples for the CELT concealment handover.
    pub prev_pitch_lag: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SilkError {
    InvalidRate,
    InvalidFrameSize,
    Internal,
}

pub(crate) struct SilkDecoder {
    #[cfg(test)]
    pub(crate) header_end: (u32, u32),
    channels: [Channel; 2],
    stereo: stereo::Stereo,
    channels_api: usize,
    channels_internal: usize,
    prev_mid_only: bool,
}

/// One SILK channel, including its entropy and parameter decoder.
struct Channel {
    params: ChannelState,
    prev_gain_q16: i32,
    exc_q14: [i32; MAX_FRAME_LENGTH],
    lpc_q14: [i32; MAX_LPC_ORDER],
    history: [i16; MAX_FRAME_LENGTH + 2 * MAX_SUBFRAME],
    lag_prev: i32,
    prev_signal: i8,
    subframe: usize,
    frame: usize,
    ltp_mem: usize,
    decoded: usize,
    frames_per_packet: usize,
    lbrr: [bool; MAX_FRAMES_PER_PACKET],
    resampler: resampler::Resampler,
    plc: plc::Plc,
    cng: cng::Cng,
}

#[derive(Default)]
pub(crate) struct DecoderControl {
    pitch_l: [i32; MAX_NB_SUBFR],
    gains_q16: [i32; MAX_NB_SUBFR],
    pred_coef_q12: [[i16; MAX_LPC_ORDER]; 2],
    ltp_coef_q14: [i16; LTP_ORDER * MAX_NB_SUBFR],
    ltp_scale_q14: i32,
}

#[cfg(test)]
mod tests {
    use super::pitch_est_tables::*;
    use super::resampler_rom::*;
    use super::table_lsf_cos::*;
    use super::tables_gain::*;
    use super::tables_ltp::*;
    use super::tables_nlsf_cb_nb_mb::*;
    use super::tables_nlsf_cb_wb::*;
    use super::tables_other::*;
    use super::tables_pitch_lag::*;
    use super::tables_pulses_per_block::*;

    // FNV-1a over the verified literals, in little endian. Follow the decoder's
    // slices through the two codebooks and the LTP and LBRR pointer tables.
    #[test]
    fn silk_tables_are_the_reference() {
        let mut hash = 2166136261u32;
        macro_rules! add {
            ($values:expr) => {
                for value in $values {
                    for byte in value.to_le_bytes() {
                        hash = (hash ^ u32::from(byte)).wrapping_mul(16777619);
                    }
                }
            };
        }
        for row in CB_LAGS_STAGE2_10_MS {
            add!(row);
        }
        for row in CB_LAGS_STAGE3_10_MS {
            add!(row);
        }
        for row in CB_LAGS_STAGE2 {
            add!(row);
        }
        for row in CB_LAGS_STAGE3 {
            add!(row);
        }
        for row in RESAMPLER_FRAC_FIR_12 {
            add!(row);
        }
        add!(RESAMPLER_UP2_HQ_0);
        add!(RESAMPLER_UP2_HQ_1);
        add!(LSFCOSTAB_FIX_Q12);
        for row in GAIN_ICDF {
            add!(row);
        }
        add!(DELTA_GAIN_ICDF);
        add!(LTP_PER_INDEX_ICDF);
        for row in LTP_GAIN_ICDF_PTRS {
            add!(row);
        }
        for book in LTP_VQ_PTRS_Q7 {
            for row in book {
                add!(row);
            }
        }
        for cb in [&NLSF_CB_NB_MB, &NLSF_CB_WB] {
            add!([cb.n_vectors, cb.order, cb.quant_step_size_q16]);
            add!(cb.cb1_nlsf_q8);
            add!(cb.cb1_wght_q9);
            add!(cb.cb1_icdf);
            add!(cb.pred_q8);
            add!(cb.ec_sel);
            add!(cb.ec_icdf);
            add!(cb.delta_min_q15);
        }
        add!(STEREO_PRED_QUANT_Q13);
        add!(STEREO_PRED_JOINT_ICDF);
        add!(STEREO_ONLY_CODE_MID_ICDF);
        for row in LBRR_FLAGS_ICDF_PTR {
            add!(row);
        }
        add!(LSB_ICDF);
        add!(LTPSCALE_ICDF);
        add!(TYPE_OFFSET_VAD_ICDF);
        add!(TYPE_OFFSET_NO_VAD_ICDF);
        add!(NLSF_INTERPOLATION_FACTOR_ICDF);
        for row in QUANTIZATION_OFFSETS_Q10 {
            add!(row);
        }
        add!(LTPSCALES_TABLE_Q14);
        add!(UNIFORM3_ICDF);
        add!(UNIFORM4_ICDF);
        add!(UNIFORM5_ICDF);
        add!(UNIFORM6_ICDF);
        add!(UNIFORM8_ICDF);
        add!(NLSF_EXT_ICDF);
        add!(PITCH_LAG_ICDF);
        add!(PITCH_DELTA_ICDF);
        add!(PITCH_CONTOUR_ICDF);
        add!(PITCH_CONTOUR_NB_ICDF);
        add!(PITCH_CONTOUR_10_MS_ICDF);
        add!(PITCH_CONTOUR_10_MS_NB_ICDF);
        for row in PULSES_PER_BLOCK_ICDF {
            add!(row);
        }
        for row in RATE_LEVELS_ICDF {
            add!(row);
        }
        add!(SHELL_CODE_TABLE0);
        add!(SHELL_CODE_TABLE1);
        add!(SHELL_CODE_TABLE2);
        add!(SHELL_CODE_TABLE3);
        add!(SHELL_CODE_TABLE_OFFSETS);
        add!(SIGN_ICDF);
        add!(super::nlsf2a::ORDERING10);
        add!(super::nlsf2a::ORDERING16);
        assert_eq!(hash, 0x2b1e9eb2);
    }
}
