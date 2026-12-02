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
// Ported to Rust from libopus 1.5.2 silk/code_signs.c.

use super::{tables_pulses_per_block::SIGN_ICDF, SHELL_CODEC_FRAME_LENGTH};
use crate::range::RangeDecoder;

pub(super) fn decode_signs(
    dec: &mut RangeDecoder<'_>,
    pulses: &mut [i16],
    length: usize,
    signal_type: i8,
    offset_type: i8,
    sums: &[usize],
) {
    let start = 7 * (offset_type as usize + 2 * signal_type as usize);
    let blocks = (length + SHELL_CODEC_FRAME_LENGTH / 2) / SHELL_CODEC_FRAME_LENGTH;
    for (block, &sum) in pulses
        .chunks_exact_mut(SHELL_CODEC_FRAME_LENGTH)
        .zip(&sums[..blocks])
    {
        if sum > 0 {
            let icdf = [SIGN_ICDF[start + (sum & 31).min(6)], 0];
            for pulse in block {
                if *pulse > 0 {
                    *pulse *= ((dec.icdf(&icdf, 8) as i16) << 1) - 1;
                }
            }
        }
    }
}
