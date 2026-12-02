/***********************************************************************
Copyright (c) 2013, Koen Vos. All rights reserved.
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
// Ported to Rust from libopus 1.5.2 silk/LPC_fit.c.

use super::{
    bwexpander_32::bwexpander_32,
    macros::{rshift_round, sat16},
};

pub(super) fn lpc_fit(out: &mut [i16], input: &mut [i32], q_out: i32, q_in: i32) {
    let shift = q_in - q_out;
    for _ in 0..10 {
        let mut peak = 0;
        let mut index = 0;
        for (i, &a) in input.iter().enumerate() {
            if a.abs() > peak {
                peak = a.abs();
                index = i as i32;
            }
        }
        let peak = rshift_round(peak, shift);
        if peak <= i32::from(i16::MAX) {
            for (dst, &a) in out.iter_mut().zip(input.iter()) {
                *dst = rshift_round(a, shift) as i16;
            }
            return;
        }
        let peak = peak.min(163838);
        let chirp_q16 =
            65470 - (((peak - i32::from(i16::MAX)) << 14) / ((peak * (index + 1)) >> 2));
        bwexpander_32(input, chirp_q16);
    }
    for (dst, a) in out.iter_mut().zip(input) {
        *dst = sat16(rshift_round(*a, shift));
        *a = i32::from(*dst) << shift;
    }
}
