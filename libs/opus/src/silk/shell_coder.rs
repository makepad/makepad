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
// Ported to Rust from libopus 1.5.2 silk/shell_coder.c.

use super::tables_pulses_per_block::*;
use crate::range::RangeDecoder;

#[inline]
fn decode_split(dec: &mut RangeDecoder<'_>, parent: i16, table: &[u8]) -> (i16, i16) {
    if parent == 0 {
        return (0, 0);
    }
    let offset = SHELL_CODE_TABLE_OFFSETS[parent as usize] as usize;
    let left = dec.icdf(&table[offset..], 8) as i16;
    (left, parent - left)
}

pub(super) fn shell_decoder(pulses: &mut [i16], dec: &mut RangeDecoder<'_>, count: i16) {
    debug_assert_eq!(pulses.len(), 16);
    // The range symbols visit the left subtree in full before the right.
    let (l, r) = decode_split(dec, count, &SHELL_CODE_TABLE3);
    for (half, block8) in [l, r].into_iter().zip(pulses.chunks_exact_mut(8)) {
        let (l, r) = decode_split(dec, half, &SHELL_CODE_TABLE2);
        for (quarter, block4) in [l, r].into_iter().zip(block8.chunks_exact_mut(4)) {
            let (l, r) = decode_split(dec, quarter, &SHELL_CODE_TABLE1);
            for (pair, dst) in [l, r].into_iter().zip(block4.chunks_exact_mut(2)) {
                (dst[0], dst[1]) = decode_split(dec, pair, &SHELL_CODE_TABLE0);
            }
        }
    }
}
