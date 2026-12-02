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
// Ported to Rust from libopus 1.5.2 silk/NLSF_stabilize.c.

use super::{
    macros::{add_sat16, rshift_round},
    sort::insertion_sort_increasing_all_values_int16,
};

pub(super) fn nlsf_stabilize(nlsf: &mut [i16], delta: &[i16]) {
    let len = nlsf.len();
    debug_assert!(delta[len] >= 1);
    let top = (1 << 15) - i32::from(delta[len]);
    for _ in 0..20 {
        let mut lowest = i32::from(nlsf[0]) - i32::from(delta[0]);
        let mut index = 0;
        for i in 1..len {
            let gap = i32::from(nlsf[i]) - i32::from(nlsf[i - 1]) - i32::from(delta[i]);
            if gap < lowest {
                lowest = gap;
                index = i;
            }
        }
        let gap = top - i32::from(nlsf[len - 1]);
        if gap < lowest {
            lowest = gap;
            index = len;
        }
        if lowest >= 0 {
            return;
        }
        if index == 0 {
            nlsf[0] = delta[0];
        } else if index == len {
            nlsf[len - 1] = top as i16;
        } else {
            let spacing = i32::from(delta[index]);
            let half = spacing >> 1;
            let min = delta[..index].iter().map(|&d| i32::from(d)).sum::<i32>() + half;
            let max = (1 << 15)
                - delta[index + 1..=len]
                    .iter()
                    .map(|&d| i32::from(d))
                    .sum::<i32>()
                - half;
            let center = rshift_round(i32::from(nlsf[index - 1]) + i32::from(nlsf[index]), 1)
                .clamp(min, max);
            nlsf[index - 1] = (center - half) as i16;
            nlsf[index] = (center - half + spacing) as i16;
        }
    }
    insertion_sort_increasing_all_values_int16(nlsf);
    nlsf[0] = nlsf[0].max(delta[0]);
    for i in 1..len {
        nlsf[i] = nlsf[i].max(add_sat16(nlsf[i - 1], delta[i]));
    }
    nlsf[len - 1] = nlsf[len - 1].min(top as i16);
    for i in (0..len - 1).rev() {
        nlsf[i] = nlsf[i].min(nlsf[i + 1] - delta[i + 1]);
    }
}
