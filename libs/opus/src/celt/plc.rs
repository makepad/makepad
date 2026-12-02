/* Copyright (c) 2007-2008 CSIRO
   Copyright (c) 2007-2010 Xiph.Org Foundation
   Copyright (c) 2008 Gregory Maxwell
   Written by Jean-Marc Valin and Gregory Maxwell */
/*
   Redistribution and use in source and binary forms, with or without
   modification, are permitted provided that the following conditions
   are met:

   - Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.

   - Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in the
   documentation and/or other materials provided with the distribution.

   THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
   ``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
   LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
   A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER
   OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
   EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
   PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
   PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
   LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
   NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
   SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
*/
// Ported to Rust from libopus 1.5.2 celt/celt_decoder.c.

use super::bands::celt_lcg_rand;
use super::decoder::{celt_synthesis, prefilter_and_fold, FrameState, CHANNEL_STRIDE, HISTORY};
use super::lpc::{celt_autocorr, celt_fir, celt_iir, celt_lpc, CELT_LPC_ORDER, MAX_PERIOD};
use super::mode::{Mode48, NB_BANDS, OVERLAP};
use super::pitch::{pitch_downsample, pitch_search};
use super::vq::{celt_inner_prod, celt_sqrt, renormalise_vector};
use crate::MAX_FRAME;

const PLC_PITCH_LAG_MAX: usize = 720;
const PLC_PITCH_LAG_MIN: usize = 100;

fn celt_plc_pitch_search(history: &[f32]) -> usize {
    let mut low = [0.0; HISTORY / 2];
    let mut channels = history.chunks_exact(CHANNEL_STRIDE);
    pitch_downsample(channels.next().unwrap(), channels.next(), &mut low);
    PLC_PITCH_LAG_MAX - pitch_search(
        &low[PLC_PITCH_LAG_MAX / 2..], &low, HISTORY - PLC_PITCH_LAG_MAX,
        PLC_PITCH_LAG_MAX - PLC_PITCH_LAG_MIN,
    )
}

fn conceal_pitch_channel(
    memory: &mut [f32], lpc: &mut [f32; CELT_LPC_ORDER], window: &[f32; OVERLAP],
    size: usize, pitch: usize, first_loss: bool,
) {
    let exc_len = (2 * pitch).min(MAX_PERIOD);
    if first_loss {
        let mut ac = [0.0; CELT_LPC_ORDER + 1];
        celt_autocorr(&memory[HISTORY - MAX_PERIOD..HISTORY], window, &mut ac);
        ac[0] *= 1.0001;
        for (i, a) in ac.iter_mut().enumerate().skip(1) {
            *a -= *a * (0.008f32 * 0.008) * i as f32 * i as f32;
        }
        celt_lpc(&ac, lpc);
    }

    // The float FIR can read the unshifted history directly. Its separate
    // output holds precisely the portion of the excitation needed below.
    let mut excitation = [0.0; MAX_PERIOD];
    let exc = &mut excitation[..exc_len];
    celt_fir(&memory[HISTORY - exc_len - CELT_LPC_ORDER..HISTORY], lpc, exc);
    let (older, newer) = exc.split_at(exc_len / 2);
    let (mut e1, mut e2) = (1.0_f32, 1.0_f32);
    for (&a, &b) in newer.iter().zip(older) {
        e1 += a * a;
        e2 += b * b;
    }
    let decay = celt_sqrt(e1.min(e2) / e2);
    let mut attenuation = if first_loss { decay } else { 0.8 * decay };
    memory.copy_within(size..HISTORY, 0);
    let (past, out) = memory.split_at_mut(HISTORY - size);
    let last_period = &past[past.len() - pitch..];
    let mut s1 = 0.0;
    for (period, chunk) in out.chunks_mut(pitch).enumerate() {
        if period != 0 {
            attenuation *= decay;
        }
        for (j, sample) in chunk.iter_mut().enumerate() {
            *sample = attenuation * exc[exc_len - pitch + j];
            s1 += last_period[j] * last_period[j];
        }
    }
    celt_iir(out, lpc, &past[past.len() - CELT_LPC_ORDER..]);
    let s2 = celt_inner_prod(out, out);
    // The ordered comparison also catches a NaN from the synthesis filter.
    if !(s1 > 0.2 * s2) {
        out.fill(0.0);
    } else if s1 < s2 {
        let ratio = celt_sqrt((s1 + 1.0) / (s2 + 1.0));
        for (v, &w) in out[..OVERLAP].iter_mut().zip(window) {
            *v *= 1.0 - w * (1.0 - ratio);
        }
        for v in &mut out[OVERLAP..] {
            *v *= ratio;
        }
    }
}

pub(super) fn celt_decode_lost(
    mode: &Mode48, st: &mut FrameState, history: &mut [f32], start: usize, end: usize, lm: usize,
) {
    let size = OVERLAP << lm;
    let channels = history.len() / CHANNEL_STRIDE;
    let first_loss = st.loss_duration == 0;
    if st.loss_duration >= 40 || start != 0 || st.skip_plc {
        for memory in history.chunks_exact_mut(CHANNEL_STRIDE) {
            memory.copy_within(size.., 0);
        }
        if st.prefilter_and_fold {
            prefilter_and_fold(history, size, st.postfilter, mode);
        }
        // All 21 bands are effective in the standard 48 kHz mode.
        let eff_end = start.max(end.min(NB_BANDS));
        let decay = if first_loss { 1.5 } else { 0.5 };
        let mut x = [0.0; 2 * MAX_FRAME];
        for c in 0..channels {
            for band in start..end {
                let i = c * NB_BANDS + band;
                st.old_band_e[i] = st.background_log_e[i].max(st.old_band_e[i] - decay);
            }
            for band in start..eff_end {
                let offset = c * size;
                let begin = offset + ((mode.bands[band] as usize) << lm);
                let end = offset + ((mode.bands[band + 1] as usize) << lm);
                let noise = &mut x[begin..end];
                for sample in noise.iter_mut() {
                    st.rng = celt_lcg_rand(st.rng);
                    *sample = ((st.rng as i32) >> 20) as f32;
                }
                renormalise_vector(noise, 1.0);
            }
        }
        celt_synthesis(mode, &x, history, &st.old_band_e, start, eff_end, channels, false, lm, false);
        st.prefilter_and_fold = false;
        st.skip_plc = true;
    } else {
        if first_loss {
            st.last_pitch_index = celt_plc_pitch_search(history);
        }
        for (c, memory) in history.chunks_exact_mut(CHANNEL_STRIDE).enumerate() {
            conceal_pitch_channel(memory, &mut st.lpc[c], &mode.window, size, st.last_pitch_index, first_loss);
        }
        st.prefilter_and_fold = true;
    }
    st.loss_duration = (st.loss_duration + (1 << lm)).min(10000);
}
