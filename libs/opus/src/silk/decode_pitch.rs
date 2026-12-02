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
// Ported to Rust from libopus 1.5.2 silk/decode_pitch.c.

use super::{pitch_est_tables::*, PE_MAX_LAG_MS, PE_MIN_LAG_MS};

pub(super) fn decode_pitch(lag_index: i16, contour: i8, lags: &mut [i32], fs_khz: i32) {
    let min_lag = PE_MIN_LAG_MS * fs_khz;
    let max_lag = PE_MAX_LAG_MS * fs_khz;
    let base = min_lag + i32::from(lag_index);
    let nb_subfr = lags.len();
    for (k, lag) in lags.iter_mut().enumerate() {
        let column = contour as usize;
        let offset = match (fs_khz, nb_subfr) {
            (8, 4) => CB_LAGS_STAGE2[k][column],
            (8, 2) => CB_LAGS_STAGE2_10_MS[k][column],
            (_, 4) => CB_LAGS_STAGE3[k][column],
            (_, 2) => CB_LAGS_STAGE3_10_MS[k][column],
            _ => unreachable!("SILK uses two or four subframes"),
        };
        *lag = (base + i32::from(offset)).clamp(min_lag, max_lag);
    }
}
