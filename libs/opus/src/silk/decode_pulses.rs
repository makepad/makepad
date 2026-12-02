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
// Ported to Rust from libopus 1.5.2 silk/decode_pulses.c.

use super::{
    code_signs::decode_signs,
    shell_coder::shell_decoder,
    tables_other::LSB_ICDF,
    tables_pulses_per_block::{PULSES_PER_BLOCK_ICDF, RATE_LEVELS_ICDF},
    MAX_NB_SHELL_BLOCKS, N_RATE_LEVELS, SHELL_CODEC_FRAME_LENGTH, SILK_MAX_PULSES,
};
use crate::range::RangeDecoder;

/// The 120-sample frame codes eight whole shells, including its eight padding samples.
pub(super) fn decode_pulses(
    dec: &mut RangeDecoder<'_>,
    pulses: &mut [i16],
    signal_type: i8,
    offset_type: i8,
    frame_length: usize,
) {
    let level = dec.icdf(&RATE_LEVELS_ICDF[signal_type as usize >> 1], 8);
    let blocks = frame_length.div_ceil(SHELL_CODEC_FRAME_LENGTH);
    debug_assert!(blocks * SHELL_CODEC_FRAME_LENGTH == frame_length || frame_length == 120);
    let pulses = &mut pulses[..blocks * SHELL_CODEC_FRAME_LENGTH];
    let mut sums = [0; MAX_NB_SHELL_BLOCKS];
    let mut shifts = [0; MAX_NB_SHELL_BLOCKS];
    for i in 0..blocks {
        sums[i] = dec.icdf(&PULSES_PER_BLOCK_ICDF[level], 8);
        while sums[i] == SILK_MAX_PULSES + 1 {
            shifts[i] += 1;
            let skip = usize::from(shifts[i] == 10);
            sums[i] = dec.icdf(&PULSES_PER_BLOCK_ICDF[N_RATE_LEVELS - 1][skip..], 8);
        }
    }
    for (i, block) in pulses
        .chunks_exact_mut(SHELL_CODEC_FRAME_LENGTH)
        .enumerate()
    {
        if sums[i] == 0 {
            block.fill(0);
        } else {
            shell_decoder(block, dec, sums[i] as i16);
        }
    }
    for (i, block) in pulses
        .chunks_exact_mut(SHELL_CODEC_FRAME_LENGTH)
        .enumerate()
    {
        if shifts[i] > 0 {
            for value in block {
                let mut magnitude = i32::from(*value);
                for _ in 0..shifts[i] {
                    magnitude = (magnitude << 1) + dec.icdf(&LSB_ICDF, 8) as i32;
                }
                *value = magnitude as i16;
            }
            sums[i] |= shifts[i] << 5;
        }
    }
    decode_signs(dec, pulses, frame_length, signal_type, offset_type, &sums);
}

#[test]
fn pulses_decode_within_the_shell_codes_bounds() {
    use super::MAX_FRAME_LENGTH;
    let mut seed = 0xf17e11u32;
    let mut bytes = [0; 96];
    let mut saw_shift = false;
    let mut saw_limit = false;
    let mut saw_negative = false;
    for i in 0..48 {
        for byte in &mut bytes {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *byte = (seed >> 24) as u8;
        }
        if i == 0 {
            bytes.fill(255);
        }
        let signal = (i % 3) as i8;
        let offset = (i % 2) as i8;
        let len: usize = [80, 120, 160, 240, 320][i % 5];
        let blocks = len.div_ceil(16);
        let mut actual = [i16::MIN; MAX_FRAME_LENGTH + 1];
        decode_pulses(
            &mut RangeDecoder::new(&bytes),
            &mut actual,
            signal,
            offset,
            len,
        );
        assert_eq!(actual[blocks * 16], i16::MIN, "write after padded frame");
        // Read just the independent block headers. Strip the coded low bits and
        // signs from the final samples to recover each header's shell count.
        let mut header = RangeDecoder::new(&bytes);
        let level = header.icdf(&RATE_LEVELS_ICDF[signal as usize >> 1], 8);
        for block in actual[..blocks * 16].chunks_exact(16) {
            let mut count = header.icdf(&PULSES_PER_BLOCK_ICDF[level], 8);
            let mut shift = 0;
            while count == 17 {
                shift += 1;
                let cdf = &PULSES_PER_BLOCK_ICDF[9];
                count = header.icdf(if shift < 10 { cdf } else { &cdf[1..] }, 8);
            }
            saw_shift |= shift != 0;
            saw_limit |= shift == 10;
            saw_negative |= block.iter().any(|&v| v < 0);
            let sum: usize = block
                .iter()
                .map(|&v| usize::from(v.unsigned_abs()) >> shift)
                .sum();
            assert_eq!(sum, count, "shell count in frame {i}, shift {shift}");
        }
    }
    assert!(
        saw_negative && saw_shift && saw_limit,
        "sign and LSB escape coverage"
    );
}
