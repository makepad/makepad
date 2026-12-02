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
// Ported to Rust from libopus 1.5.2 silk/LPC_inv_pred_gain.c.

use super::{
    macros::{clz32, inverse32_varq, rshift_round64, smmul, sub_sat32},
    MIN_INV_GAIN_Q30, SILK_MAX_ORDER_LPC,
};

const QA: i32 = 24;
const A_LIMIT: i32 = 16773022; // SILK_FIX_CONST(0.99975, QA)

fn lpc_inverse_pred_gain_qa(a: &mut [i32]) -> i32 {
    let mut gain_q30 = 1 << 30;
    for k in (0..a.len()).rev() {
        if !(-A_LIMIT..=A_LIMIT).contains(&a[k]) {
            return 0;
        }
        let rc_q31 = -(a[k] << (31 - QA));
        let mult1_q30 = (1 << 30) - smmul(rc_q31, rc_q31);
        debug_assert!(mult1_q30 > (1 << 15) && mult1_q30 <= (1 << 30));
        gain_q30 = smmul(gain_q30, mult1_q30) << 2;
        debug_assert!((0..=1 << 30).contains(&gain_q30));
        if gain_q30 < MIN_INV_GAIN_Q30 {
            return 0;
        }
        if k == 0 {
            break;
        }
        let mult_q = 32 - clz32(mult1_q30);
        let mult2 = inverse32_varq(mult1_q30, mult_q + 30);
        let update = |x: i32, y: i32| {
            let reflected = rshift_round64(i64::from(y) * i64::from(rc_q31), 31) as i32;
            let scaled = i64::from(sub_sat32(x, reflected)) * i64::from(mult2);
            i32::try_from(rshift_round64(scaled, mult_q))
        };
        for n in 0..(k + 1) / 2 {
            let other = k - n - 1;
            let (x, y) = (a[n], a[other]);
            let (Ok(left), Ok(right)) = (update(x, y), update(y, x)) else {
                return 0;
            };
            a[n] = left;
            a[other] = right;
        }
    }
    gain_q30
}

pub(super) fn lpc_inverse_pred_gain(a_q12: &[i16]) -> i32 {
    let mut work = [0; SILK_MAX_ORDER_LPC];
    let mut dc_response = 0;
    for (i, &coef) in a_q12.iter().enumerate() {
        dc_response += i32::from(coef);
        work[i] = i32::from(coef) << (QA - 12);
    }
    if dc_response >= 4096 {
        return 0;
    }
    lpc_inverse_pred_gain_qa(&mut work[..a_q12.len()])
}
