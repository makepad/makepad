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
// Ported to Rust from libopus 1.5.2 silk/NLSF2A.c.

use super::{
    bwexpander_32::bwexpander_32,
    lpc_fit::lpc_fit,
    lpc_inv_pred_gain::lpc_inverse_pred_gain,
    macros::{rshift_round, rshift_round64},
    table_lsf_cos::LSFCOSTAB_FIX_Q12,
    MAX_LPC_ORDER, MAX_LPC_STABILIZE_ITERATIONS,
};

const QA: i32 = 16;
pub(crate) const ORDERING16: [u8; 16] = [0, 15, 8, 7, 4, 11, 12, 3, 2, 13, 10, 5, 6, 9, 14, 1];
pub(crate) const ORDERING10: [u8; 10] = [0, 9, 6, 3, 4, 5, 8, 1, 2, 7];

fn find_poly(out: &mut [i32], cos: &[i32], half: usize) {
    out[0] = 1 << QA;
    out[1] = -cos[0];
    for k in 1..half {
        let f = i64::from(cos[2 * k]);
        let product = |a: i32| rshift_round64(f * i64::from(a), QA) as i32;
        out[k + 1] = (out[k - 1] << 1) - product(out[k]);
        for n in (2..=k).rev() {
            out[n] += out[n - 2] - product(out[n - 1]);
        }
        out[1] -= cos[2 * k];
    }
}

pub(super) fn nlsf2a(a_q12: &mut [i16], nlsf: &[i16]) {
    let d = nlsf.len();
    let ordering: &[u8] = match d {
        10 => &ORDERING10,
        16 => &ORDERING16,
        _ => unreachable!("SILK LPC order"),
    };
    let mut cos = [0; MAX_LPC_ORDER];
    for (k, &lsf) in nlsf.iter().enumerate() {
        debug_assert!(lsf >= 0);
        let i = (lsf >> 8) as usize;
        let frac = i32::from(lsf & 255);
        let base = i32::from(LSFCOSTAB_FIX_Q12[i]);
        let delta = i32::from(LSFCOSTAB_FIX_Q12[i + 1]) - base;
        cos[ordering[k] as usize] = rshift_round((base << 8) + delta * frac, 20 - QA);
    }
    let half = d / 2;
    let mut p = [0; MAX_LPC_ORDER / 2 + 1];
    let mut q = [0; MAX_LPC_ORDER / 2 + 1];
    find_poly(&mut p, &cos, half);
    find_poly(&mut q, &cos[1..], half);
    let mut a32 = [0; MAX_LPC_ORDER];
    for k in 0..half {
        let sum = p[k + 1] + p[k];
        let diff = q[k + 1] - q[k];
        a32[k] = -diff - sum;
        a32[d - k - 1] = diff - sum;
    }
    let a32 = &mut a32[..d];
    lpc_fit(a_q12, a32, 12, QA + 1);
    let mut i = 0;
    while lpc_inverse_pred_gain(a_q12) == 0 && i < MAX_LPC_STABILIZE_ITERATIONS {
        bwexpander_32(a32, 65536 - (2 << i));
        for (dst, &coef) in a_q12.iter_mut().zip(a32.iter()) {
            *dst = rshift_round(coef, QA + 1 - 12) as i16;
        }
        i += 1;
    }
}

#[test]
fn every_nlsf_codebook_path_gives_a_stable_filter() {
    use super::{
        nlsf_decode::nlsf_decode, tables_nlsf_cb_nb_mb::NLSF_CB_NB_MB,
        tables_nlsf_cb_wb::NLSF_CB_WB,
    };
    let mut seed = 0x4c534621u32;
    for cb in [&NLSF_CB_NB_MB, &NLSF_CB_WB] {
        let order = cb.order as usize;
        let mut indices = [0; MAX_LPC_ORDER + 1];
        let mut lsf = [0; MAX_LPC_ORDER];
        let mut a = [0; MAX_LPC_ORDER];
        for first in 0..cb.n_vectors {
            indices[0] = first as i8;
            for path in 0..5 {
                for residual in &mut indices[1..=order] {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    *residual = match path {
                        0 => -10,
                        1 => 10,
                        2 => 0,
                        _ => ((seed >> 16) % 21) as i8 - 10,
                    };
                }
                nlsf_decode(&mut lsf[..order], &indices, cb);
                for (k, pair) in lsf[..order].windows(2).enumerate() {
                    assert!(
                        i32::from(pair[1]) - i32::from(pair[0])
                            >= i32::from(cb.delta_min_q15[k + 1]),
                        "LSF spacing at {k}"
                    );
                }
                assert!(lsf[0] >= cb.delta_min_q15[0]);
                assert!(32768 - i32::from(lsf[order - 1]) >= i32::from(cb.delta_min_q15[order]));
                nlsf2a(&mut a[..order], &lsf[..order]);
                assert!(
                    lpc_inverse_pred_gain(&a[..order]) > 0,
                    "order {order}, vector {first}, path {path}"
                );
            }
        }
    }
}
