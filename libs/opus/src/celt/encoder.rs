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
// Ported to Rust from libopus 1.5.2 celt/celt_encoder.c.

use super::analysis::{
    alloc_trim_analysis, dynalloc_analysis, patch_transient_decision, stereo_analysis, tf_analysis,
    transient_analysis,
};
use super::bands::{
    compute_band_energies, hysteresis_decision, normalise_bands, quant_all_bands, spreading_decision,
};
use super::comb::{comb_filter, comb_filter_const, Postfilter, MIN_PERIOD};
use super::energy::{amp2_log2, quant_coarse_energy, quant_energy_finalise, quant_fine_energy};
use super::mode::{Mode48, MAX_LM, NB_BANDS, OVERLAP};
use super::pitch::{pitch_downsample, pitch_search, remove_doubling, MAX_PERIOD};
use super::rate::{clt_compute_allocation, init_caps};
use super::tables::{SPREAD_ICDF, TAPSET_ICDF, TF_SELECT_TABLE, TRIM_ICDF};
use crate::range::{Coder, RangeEncoder};
use crate::{Channels, MAX_FRAME};

const SPREAD_NORMAL: usize = 2;
const INTENSITY_THRESHOLDS: [f32; NB_BANDS] = [
    1., 2., 3., 4., 5., 6., 7., 8., 16., 24., 36., 44., 50., 56., 62., 67., 72., 79., 88.,
    106., 134.,
];
const INTENSITY_HYSTERESIS: [f32; NB_BANDS] = [
    1., 1., 1., 1., 1., 1., 1., 2., 2., 2., 2., 2., 2., 2., 3., 3., 4., 5., 6., 8., 8.,
];

pub(crate) struct CeltEncoder {
    mode: &'static Mode48,
    channels: Channels,
    pub(crate) loss_rate: u8,
    force_intra: bool,
    disable_pf: bool,
    rng: u32,
    delayed_intra: f32,
    last_coded_bands: usize,
    intensity: usize,
    consec_transient: u32,
    spread_decision: usize,
    tonal_average: i32,
    hf_average: i32,
    tapset_decision: i32,
    preemph_mem: [f32; 2],
    overlap_max: f32,
    prefilter: Postfilter,
    in_mem: [[f32; OVERLAP]; 2],
    prefilter_mem: [[f32; MAX_PERIOD]; 2],
    // Capture the newly filtered samples before the MDCT when the inversion test requests them.
    #[cfg(test)]
    prefilter_output: Option<Vec<f32>>,
    old_band_e: [f32; 2 * NB_BANDS],
    old_log_e: [f32; 2 * NB_BANDS],
    old_log_e2: [f32; 2 * NB_BANDS],
    energy_error: [f32; 2 * NB_BANDS],
    spec_avg: f32,
}

fn celt_preemphasis(
    pcm: &[f32],
    out: &mut [f32],
    channels: usize,
    coef: f32,
    mem: &mut f32,
    clip: bool,
) {
    for (dst, sample) in out.iter_mut().zip(pcm.iter().step_by(channels)) {
        let mut x = sample * 32768.0;
        if clip {
            x = x.clamp(-65536.0, 65536.0);
        }
        *dst = x - *mem;
        *mem = coef * x;
    }
}

fn compute_mdcts(
    mode: &Mode48,
    input: &[f32],
    freq: &mut [f32],
    short_blocks: bool,
    lm: usize,
    channels: usize,
    stream_channels: usize,
) {
    let size = OVERLAP << lm;
    let (blocks, shift) = if short_blocks {
        (1 << lm, MAX_LM)
    } else {
        (1, MAX_LM - lm)
    };
    let hop = size / blocks;
    for (src, dst) in input
        .chunks_exact(size + OVERLAP)
        .zip(freq.chunks_exact_mut(size))
        .take(channels)
    {
        for b in 0..blocks {
            mode.mdct
                .clt_mdct_forward(&src[b * hop..], &mut dst[b..], &mode.window, shift, blocks);
        }
    }
    if channels == 2 && stream_channels == 1 {
        let (left, right) = freq.split_at_mut(size);
        for (l, r) in left.iter_mut().zip(right.iter()) {
            *l = 0.5 * *l + 0.5 * *r;
        }
    }
}

fn tf_encode(
    tf: &mut [i32],
    lm: usize,
    transient: bool,
    mut select: usize,
    bits: i32,
    mut enc: Coder<'_, '_>,
) {
    let mut logp = if transient { 2 } else { 4 };
    let reserve = lm > 0 && enc.tell() + logp + 1 <= bits;
    let budget = bits - i32::from(reserve);
    let mut curr = 0;
    let mut changed = 0;
    for flag in tf.iter_mut() {
        if enc.tell() + logp <= budget {
            enc.bit_logp(*flag != curr, logp as u32);
            curr = *flag;
            changed |= curr;
        } else {
            *flag = curr;
        }
        logp = if transient { 4 } else { 5 };
    }
    let table = &TF_SELECT_TABLE[lm][4 * usize::from(transient)..];
    if reserve && table[changed as usize] != table[2 + changed as usize] {
        enc.bit_logp(select != 0, 1);
    } else {
        select = 0;
    }
    for flag in tf {
        *flag = i32::from(table[2 * select + *flag as usize]);
    }
}

impl CeltEncoder {
    pub(crate) fn new(channels: Channels) -> Self {
        Self {
            mode: Mode48::get(),
            channels,
            loss_rate: 0,
            force_intra: false,
            disable_pf: false,
            rng: 0,
            delayed_intra: 1.0,
            last_coded_bands: 0,
            intensity: 0,
            consec_transient: 0,
            spread_decision: SPREAD_NORMAL,
            tonal_average: 256,
            hf_average: 0,
            tapset_decision: 0,
            preemph_mem: [0.0; 2],
            overlap_max: 0.0,
            prefilter: Postfilter::default(),
            in_mem: [[0.0; OVERLAP]; 2],
            prefilter_mem: [[0.0; MAX_PERIOD]; 2],
            #[cfg(test)]
            prefilter_output: None,
            old_band_e: [0.0; 2 * NB_BANDS],
            old_log_e: [-28.0; 2 * NB_BANDS],
            old_log_e2: [-28.0; 2 * NB_BANDS],
            energy_error: [0.0; 2 * NB_BANDS],
            spec_avg: 0.0,
        }
    }

    pub(crate) fn reset(&mut self) {
        *self = Self {
            loss_rate: self.loss_rate,
            ..Self::new(self.channels)
        };
    }

    pub(crate) fn prefill(&mut self, tail: &[f32], end: usize) {
        let mut dummy = [0; 2];
        self.encode(tail, 0, self.channels as usize, end, 2, &mut RangeEncoder::new(&mut dummy));
        self.force_intra = true;
        self.disable_pf = true;
    }

    fn run_prefilter(
        &mut self,
        input: &mut [f32],
        size: usize,
        available: usize,
        enabled: bool,
    ) -> (Postfilter, u32) {
        let mut pre = [[0.0; MAX_PERIOD + MAX_FRAME]; 2];
        for (c, frame) in input.chunks_exact(size + OVERLAP).enumerate() {
            pre[c][..MAX_PERIOD].copy_from_slice(&self.prefilter_mem[c]);
            pre[c][MAX_PERIOD..MAX_PERIOD + size].copy_from_slice(&frame[OVERLAP..]);
        }
        let mut next = Postfilter {
            period: MIN_PERIOD,
            gain: 0.0,
            tapset: self.tapset_decision as usize,
        };
        if enabled {
            let mut low = [0.0; (MAX_PERIOD + MAX_FRAME) / 2];
            let low = &mut low[..(MAX_PERIOD + size) / 2];
            let right = (self.channels == Channels::Stereo).then_some(&pre[1][..]);
            pitch_downsample(&pre[0], right, low);
            let lag = pitch_search(&low[MAX_PERIOD / 2..], low, size, MAX_PERIOD - 3 * MIN_PERIOD);
            let (period, gain) =
                remove_doubling(low, MAX_PERIOD - lag, self.prefilter.period, self.prefilter.gain);
            next.period = period.min(MAX_PERIOD - 2);
            // At complexity 6 analysis.valid is false, so max_pitch_ratio does not scale the gain.
            next.gain = 0.7 * gain;
            if self.loss_rate > 2 {
                next.gain *= 0.5;
            }
            if self.loss_rate > 4 {
                next.gain *= 0.5;
            }
            if self.loss_rate > 8 {
                next.gain = 0.0;
            }
        }
        let mut threshold = 0.2_f32;
        if next.period.abs_diff(self.prefilter.period) * 10 > next.period {
            threshold += 0.2;
        }
        if available < 25 {
            threshold += 0.1;
        }
        if available < 35 {
            threshold += 0.1;
        }
        if self.prefilter.gain > 0.4 {
            threshold -= 0.1;
        }
        if self.prefilter.gain > 0.55 {
            threshold -= 0.1;
        }
        let qgain = if next.gain < threshold.max(0.2) {
            next.gain = 0.0;
            0
        } else {
            if (next.gain - self.prefilter.gain).abs() < 0.1 {
                next.gain = self.prefilter.gain;
            }
            let quantized = ((0.5 + next.gain * 32.0 / 3.0).floor() as i32 - 1).clamp(0, 7);
            next.gain = 0.09375 * (quantized + 1) as f32;
            quantized as u32
        };
        self.prefilter.period = self.prefilter.period.max(MIN_PERIOD);
        let old = Postfilter {
            gain: -self.prefilter.gain,
            ..self.prefilter
        };
        let new = Postfilter {
            gain: -next.gain,
            ..next
        };
        let fade = if old == new || (old.gain == 0.0 && new.gain == 0.0) {
            0
        } else {
            OVERLAP
        };
        for (c, frame) in input.chunks_exact_mut(size + OVERLAP).enumerate() {
            let pre = &mut pre[c];
            let (overlap, samples) = frame.split_at_mut(OVERLAP);
            overlap.copy_from_slice(&self.in_mem[c]);
            self.prefilter_mem[c].copy_from_slice(&pre[size..size + MAX_PERIOD]);
            comb_filter_const(pre, MAX_PERIOD + fade, &mut samples[fade..], new);
            // The analysis filter reads original input, unlike the decoder's
            // recursive in-place filter. Walking backwards preserves every tap.
            for i in (0..fade).rev() {
                let pos = MAX_PERIOD + i;
                comb_filter(pre, pos, 1, old, new, &self.mode.window[i..=i]);
                samples[i] = pre[pos];
            }
            self.in_mem[c].copy_from_slice(&samples[size - OVERLAP..]);
            #[cfg(test)]
            if let Some(output) = &mut self.prefilter_output {
                output[c * size..(c + 1) * size].copy_from_slice(samples);
            }
        }
        (next, qgain)
    }

    pub(crate) fn encode(
        &mut self,
        pcm: &[f32],
        lm: usize,
        stream_channels: usize,
        end: usize,
        bytes: usize,
        enc: &mut RangeEncoder<'_>,
    ) -> u32 {
        let mode = self.mode;
        let size = OVERLAP << lm;
        let channels = self.channels as usize;
        debug_assert_eq!(pcm.len(), size * channels);
        debug_assert!((2..=1275).contains(&bytes));
        let bits = (bytes * 8) as i32;
        // CELT intensity and trim use this payload-only rate. At CBR the
        // Opus layer sets OPUS_BITRATE_MAX, so the byte budget sets the rate.
        let frame_rate = 400 >> lm;
        let equiv_rate =
            bits * frame_rate - (40 * stream_channels as i32 + 20) * (frame_rate - 50);
        let split = stream_channels * (size - OVERLAP);
        let peak = |samples: &[f32]| samples.iter().fold(0.0_f32, |peak, s| peak.max(s.abs()));
        let prev_max = self.overlap_max.max(peak(&pcm[..split]));
        self.overlap_max = peak(&pcm[split..split + stream_channels * OVERLAP]);
        let sample_max = prev_max.max(self.overlap_max);
        let silence = sample_max <= 1.0 / (1 << 24) as f32;
        let mut tell = enc.tell();
        debug_assert_eq!(tell, 1);
        enc.bit_logp(silence, 15);
        if silence {
            tell = bits;
            enc.add_to_nbits_total(tell - enc.tell());
        }
        let mut input = [0.0; 2 * (MAX_FRAME + OVERLAP)];
        let input = &mut input[..channels * (size + OVERLAP)];
        for (c, frame) in input.chunks_exact_mut(size + OVERLAP).enumerate() {
            celt_preemphasis(
                &pcm[c..],
                &mut frame[OVERLAP..],
                channels,
                mode.preemph[0],
                &mut self.preemph_mem[c],
                sample_max > 65536.0,
            );
        }
        let enabled = !self.disable_pf && !silence && bytes > 12 * stream_channels;
        let (next, qgain) = self.run_prefilter(input, size, bytes, enabled);
        // At complexity 6 analysis.valid is false. Only compute_vbr consumes pitch_change.
        let old_period = self.prefilter.period as f64;
        let _pitch_change = (next.gain > 0.4 || self.prefilter.gain > 0.4)
            && (next.period as f64 > 1.26 * old_period || (next.period as f64) < 0.79 * old_period);
        let pf_on = next.gain != 0.0;
        if !pf_on {
            if tell + 16 <= bits {
                enc.bit_logp(false, 1);
            }
        } else {
            enc.bit_logp(true, 1);
            let pitch = next.period as u32 + 1;
            let octave = pitch.ilog2() - 4;
            enc.uint(octave, 6);
            enc.bits(pitch - (16 << octave), 4 + octave);
            enc.bits(qgain, 3);
            enc.icdf(next.tapset, &TAPSET_ICDF, 2);
        }
        let (detected, mut tf_estimate, tf_chan) = transient_analysis(input, size + OVERLAP);
        let tf_chan = if stream_channels == 1 { 0 } else { tf_chan };
        let can_signal_transient = lm > 0 && enc.tell() + 3 <= bits;
        let transient_got_disabled = !can_signal_transient;
        let mut transient = detected && can_signal_transient;
        // At complexity 6 secondMdct is off: this first transform uses the
        // block length selected in the time domain.
        let mut freq = [0.0; 2 * MAX_FRAME];
        compute_mdcts(
            mode,
            input,
            &mut freq,
            transient,
            lm,
            channels,
            stream_channels,
        );
        let mut energies = [0.0; 2 * NB_BANDS];
        let mut log_e = [0.0; 2 * NB_BANDS];
        compute_band_energies(mode, &freq, &mut energies, end, stream_channels, lm);
        amp2_log2(end, end, &energies, &mut log_e, stream_channels);
        let mut follow = -10.0_f32;
        let mut frame_avg = 0.0;
        let offset = if transient { 0.5 * lm as f32 } else { 0.0 };
        for i in 0..end {
            follow = (follow - 1.0).max(log_e[i] - offset);
            if stream_channels == 2 {
                follow = follow.max(log_e[NB_BANDS + i] - offset);
            }
            frame_avg += follow;
        }
        self.spec_avg += 0.02 * (frame_avg / end as f32 - self.spec_avg).clamp(-1.5, 3.0);
        // Keep the first energies for dynamic allocation. A late switch to
        // short blocks changes their relative MDCT scale by half an octave per LM.
        let mut band_log_e2 = log_e;
        if can_signal_transient && !transient
            && patch_transient_decision(&log_e, &self.old_band_e, end, stream_channels)
        {
            transient = true;
            compute_mdcts(mode, input, &mut freq, true, lm, channels, stream_channels);
            compute_band_energies(mode, &freq, &mut energies, end, stream_channels, lm);
            amp2_log2(end, end, &energies, &mut log_e, stream_channels);
            for bands in band_log_e2.chunks_exact_mut(NB_BANDS).take(stream_channels) {
                for energy in &mut bands[..end] {
                    *energy += 0.5 * lm as f32;
                }
            }
            tf_estimate = 0.2;
        }
        if can_signal_transient {
            enc.bit_logp(transient, 3);
        }
        let mut x = [0.0; 2 * MAX_FRAME];
        normalise_bands(
            mode,
            &freq,
            &mut x,
            &energies,
            end,
            stream_channels,
            1 << lm,
        );
        let (mut offsets, importance, spread_weight, _total_boost) = dynalloc_analysis(
            mode, &log_e, &band_log_e2, &self.old_band_e, end, stream_channels, lm, bytes,
            transient,
        );
        let mut tf = [i32::from(transient); NB_BANDS];
        // Full CELT at complexity 6: only the per-stream-channel byte gate varies.
        let tf_select = if bytes >= 15 * stream_channels {
            let lambda = (20480 / bytes as i32 + 2).max(80);
            let eff_end = end.min(NB_BANDS);
            tf_analysis(
                mode, &x[tf_chan * size..(tf_chan + 1) * size], lm, transient, tf_estimate,
                lambda, &importance[..eff_end], &mut tf[..end],
            )
        } else {
            0
        };
        for c in 0..stream_channels {
            for i in c * NB_BANDS..c * NB_BANDS + end {
                if (log_e[i] - self.old_band_e[i]).abs() < 2.0 {
                    log_e[i] -= 0.25 * self.energy_error[i];
                }
            }
        }
        let mut error = [0.0; 2 * NB_BANDS];
        quant_coarse_energy(
            0,
            end,
            end,
            &log_e,
            &mut self.old_band_e,
            bits,
            &mut error,
            enc,
            stream_channels,
            lm,
            bytes,
            self.force_intra,
            &mut self.delayed_intra,
            true, // Two-pass energy is enabled at complexity 4 and above. Our level is 6.
            i32::from(self.loss_rate),
            false,
        );
        tf_encode(
            &mut tf[..end],
            lm,
            transient,
            tf_select,
            bits,
            Coder::Enc(enc),
        );
        if enc.tell() + 4 <= bits {
            self.spread_decision = if transient || bytes < 10 * stream_channels {
                SPREAD_NORMAL
            } else {
                spreading_decision(
                    mode,
                    &x,
                    &mut self.tonal_average,
                    self.spread_decision as i32,
                    &mut self.hf_average,
                    &mut self.tapset_decision,
                    pf_on && !transient,
                    end,
                    stream_channels,
                    1 << lm,
                    &spread_weight,
                )
            };
            enc.icdf(self.spread_decision, &SPREAD_ICDF, 5);
        }
        let caps = init_caps(mode, lm, stream_channels);
        let mut logp = 6;
        let mut remaining = bits << 3;
        for i in 0..end {
            let width = (stream_channels as i32 * mode.width(i)) << lm;
            let quanta = (width << 3).min(48.max(width));
            let mut loop_logp = logp;
            let mut boost = 0;
            let mut j = 0;
            while enc.tell_frac() as i32 + (loop_logp << 3) < remaining && boost < caps[i] {
                let flag = j < offsets[i];
                enc.bit_logp(flag, loop_logp as u32);
                if !flag {
                    break;
                }
                boost += quanta;
                remaining -= quanta;
                loop_logp = 1;
                j += 1;
            }
            if j != 0 {
                logp = (logp - 1).max(2);
            }
            offsets[i] = boost;
        }
        let mut dual_stereo = false;
        if stream_channels == 2 {
            dual_stereo = lm != 0 && stereo_analysis(mode, &x, lm);
            self.intensity = hysteresis_decision(
                (equiv_rate / 1000) as f32,
                &INTENSITY_THRESHOLDS,
                &INTENSITY_HYSTERESIS,
                self.intensity,
            )
            .min(end);
        }
        let trim = if enc.tell_frac() as i32 + 48 <= remaining {
            let trim = alloc_trim_analysis(
                mode, &x, &log_e, end, lm, stream_channels, tf_estimate, equiv_rate,
            );
            enc.icdf(trim, &TRIM_ICDF, 7);
            trim
        } else {
            5
        };
        let available = (bits << 3) - enc.tell_frac() as i32 - 1;
        let anti_collapse_rsv = if transient && lm >= 2 && available >= ((lm as i32 + 2) << 3) {
            8
        } else {
            0
        };
        let alloc = clt_compute_allocation(
            mode,
            0,
            end,
            &offsets,
            &caps,
            trim as i32,
            self.intensity,
            dual_stereo,
            available - anti_collapse_rsv,
            stream_channels,
            lm,
            Coder::Enc(enc),
            self.last_coded_bands,
            end - 1,
        );
        self.intensity = alloc.intensity;
        self.last_coded_bands = if self.last_coded_bands == 0 {
            alloc.coded_bands
        } else {
            alloc
                .coded_bands
                .clamp(self.last_coded_bands - 1, self.last_coded_bands + 1)
        };
        quant_fine_energy(
            0,
            end,
            &mut self.old_band_e,
            &mut error,
            &alloc.fine_quant,
            enc,
            stream_channels,
        );
        let (left, right) = x[..size * stream_channels].split_at_mut(size);
        let right = if stream_channels == 2 {
            Some(right)
        } else {
            None
        };
        let mut masks = [0; 2 * NB_BANDS];
        // Per M2, omit theta RDO and its channel weights below complexity 8
        // (libopus bands.c lines 1424 and 1583–1593).
        quant_all_bands(
            mode,
            0..end,
            left,
            right,
            &mut masks,
            &energies,
            &alloc.pulses,
            transient,
            self.spread_decision,
            alloc.dual_stereo,
            alloc.intensity,
            &tf,
            (bits << 3) - anti_collapse_rsv,
            alloc.balance,
            Coder::Enc(enc),
            lm,
            alloc.coded_bands,
            &mut self.rng,
            false,
            false,
        );
        if anti_collapse_rsv > 0 {
            enc.bits(u32::from(self.consec_transient < 2), 1);
        }
        quant_energy_finalise(
            0,
            end,
            &mut self.old_band_e,
            &mut error,
            &alloc.fine_quant,
            &alloc.fine_priority,
            bits - enc.tell(),
            enc,
            stream_channels,
        );
        self.energy_error.fill(0.0);
        for c in 0..stream_channels {
            for i in c * NB_BANDS..c * NB_BANDS + end {
                self.energy_error[i] = error[i].clamp(-0.5, 0.5);
            }
        }
        if silence {
            self.old_band_e[..stream_channels * NB_BANDS].fill(-28.0);
        }
        self.prefilter = next;
        if channels == 2 && stream_channels == 1 {
            self.old_band_e.copy_within(..NB_BANDS, NB_BANDS);
        }
        if transient {
            for i in 0..channels * NB_BANDS {
                self.old_log_e[i] = self.old_log_e[i].min(self.old_band_e[i]);
            }
        } else {
            self.old_log_e2 = self.old_log_e;
            self.old_log_e = self.old_band_e;
        }
        for c in 0..channels {
            let unused = c * NB_BANDS + end..(c + 1) * NB_BANDS;
            self.old_band_e[unused.clone()].fill(0.0);
            self.old_log_e[unused.clone()].fill(-28.0);
            self.old_log_e2[unused].fill(-28.0);
        }
        self.consec_transient = if transient || transient_got_disabled {
            self.consec_transient.saturating_add(1)
        } else {
            0
        };
        self.rng = enc.rng();
        enc.done();
        assert!(!enc.error(), "CELT exceeded its CBR payload");
        self.force_intra = false;
        self.disable_pf = false;
        self.rng
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::celt::decoder::CeltDecoder;

    fn wire_filter(packet: &[u8]) -> Postfilter {
        read_wire_filter(&mut crate::range::RangeDecoder::new(packet))
    }

    fn read_wire_filter(dec: &mut crate::range::RangeDecoder<'_>) -> Postfilter {
        // The nonsilent test payloads have room for the entire filter header.
        if dec.bit_logp(15) || !dec.bit_logp(1) {
            return Postfilter::default();
        }
        let octave = dec.uint(6);
        let period = ((16 << octave) + dec.bits(4 + octave) - 1) as usize;
        let gain = 0.09375 * (dec.bits(3) + 1) as f32;
        let tapset = dec.icdf(&TAPSET_ICDF, 2);
        Postfilter { period, gain, tapset }
    }

    #[test]
    fn the_prefilter_inverts_under_the_postfilter() {
        // The short cycle has upper harmonics for tapset selection. The long cycle
        // has a distinct shape even after the pitch search downsamples it.
        let cycles = [15, 1022].map(|period| {
            (0..period).map(|i| {
                let phase = std::f64::consts::TAU * i as f64 / period as f64;
                if period == 15 {
                    let upper = (3.0 * phase).sin() + (4.0 * phase).sin() + (5.0 * phase).sin();
                    (0.3 * phase.sin() + 0.01 * upper) as f32
                } else {
                    (1..=32).map(|k| (k as f64 * phase + (k * k) as f64).sin())
                        .sum::<f64>() as f32 * 0.02
                }
            }).collect::<Vec<_>>()
        });
        let mode = Mode48::get();
        for lm in [0, 3] {
            let size = OVERLAP << lm;
            for channels in [Channels::Mono, Channels::Stereo] {
                let count = channels as usize;
                let mut pcm = vec![0.0; size * count]; // First packet signals silence.
                for cycle in &cycles {
                    for i in 0..4 * 960 {
                        for c in 0..count {
                            pcm.push((1.0 - 0.25 * c as f32) * cycle[(i + c) % cycle.len()]);
                        }
                    }
                }
                let input: Vec<_> = (0..count).map(|c| {
                    let mut plane = vec![0.0; pcm.len() / count];
                    celt_preemphasis(&pcm[c..], &mut plane, count, mode.preemph[0], &mut 0.0, false);
                    plane
                }).collect();
                let peak = input.iter().flatten().fold(0.0_f32, |p, x| p.max(x.abs()));
                let mut encoder = CeltEncoder::new(channels);
                encoder.prefilter_output = Some(vec![0.0; size * count]);
                let mut packet = vec![0; if lm == 0 { 39 } else { 159 }];
                let mut history = vec![vec![0.0; MAX_PERIOD]; count];
                let mut wire = Vec::new();
                let frames = pcm.len() / (size * count);
                for (frame, samples) in pcm.chunks_exact(size * count).enumerate() {
                    if frame + 1 == frames {
                        encoder.loss_rate = 10; // Turn the filter off while the signal is still present.
                    }
                    encoder.encode(
                        samples, lm, count, NB_BANDS, packet.len(), &mut RangeEncoder::new(&mut packet),
                    );
                    let old = wire.last().copied().unwrap_or_default();
                    let new = wire_filter(&packet);
                    wire.push(new);
                    let output = encoder.prefilter_output.as_ref().unwrap();
                    for (c, filtered) in output.chunks_exact(size).enumerate() {
                        // Feedback for the next sample comes from the recovered signal.
                        let recovered = &mut history[c];
                        let start = recovered.len();
                        recovered.extend_from_slice(filtered);
                        comb_filter(recovered, start, size, old, new, &mode.window);
                        for (i, &got) in recovered[start..].iter().enumerate() {
                            let expected = input[c][frame * size + i];
                            let residual = (got - expected).abs();
                            assert!(
                                residual <= 1e-4 * peak,
                                "size {size}, channels {count}, frame {frame}, channel {c}, sample {i}: \
                                 recovered {got}, input {expected}, residual {residual}, peak {peak}, \
                                 old (period, gain, tapset) {:?}, new {:?}",
                                (old.period, old.gain, old.tapset), (new.period, new.gain, new.tapset),
                            );
                        }
                    }
                }

                let transitions = || wire.windows(2).map(|w| (w[0], w[1]));
                let active = || transitions().filter(|(a, b)| a.gain > 0.0 && b.gain > 0.0);
                let coverage = [
                    ("off to on", transitions().any(|(a, b)| a.gain == 0.0 && b.gain > 0.0)),
                    ("on to off", transitions().any(|(a, b)| a.gain > 0.0 && b.gain == 0.0)),
                    ("period jump", active().any(|(a, b)| 10 * a.period.abs_diff(b.period) > a.period)),
                    ("tapset change", active().any(|(a, b)| a.tapset != b.tapset)),
                    ("minimum period", wire.iter().any(|p| p.gain > 0.0 && p.period == MIN_PERIOD)),
                    ("near 1022", wire.iter().any(|p| p.gain > 0.0 && p.period.abs_diff(1022) <= 2)),
                ];
                for (requirement, seen) in coverage {
                    assert!(seen, "size {size}, channels {count}: missing {requirement}");
                }
            }
        }
    }

    fn steady_cycle(period: usize) -> Vec<f32> {
        // Repeat one cycle exactly, keeping phase continuous across packet boundaries.
        (0..period)
            .map(|i| {
                let phase = std::f64::consts::TAU * i as f64 / period as f64;
                let sample: f64 = (1..=6)
                    .map(|h| (phase * f64::from(h)).sin() / f64::from(h))
                    .sum();
                (0.2 * sample) as f32
            })
            .collect()
    }

    #[test]
    fn a_restarted_encoder_starts_intra_without_the_filter() {
        use crate::{Bandwidth, Encoder, EncoderConfig, FrameSize};

        let config = EncoderConfig {
            channels: Channels::Stereo,
            bandwidth: Bandwidth::Full,
            frame: FrameSize::Ms20,
            bitrate: 64_000,
        };
        // One cycle fits the overlap and repeats eight times in a packet.
        let cycle = steady_cycle(OVERLAP);
        let pcm: [f32; 2 * MAX_FRAME] = std::array::from_fn(|i| cycle[(i / 2 + i % 2) % OVERLAP]);
        let tail = &pcm[pcm.len() - 2 * OVERLAP..];
        let mut reused = Encoder::new(config);
        let mut fresh = Encoder::new(config);
        let mut packet = [0; 160];
        let mut other = [0; 160];
        reused.encode(&pcm, &mut packet);
        reused.restart_from(tail);
        fresh.restart_from(tail);
        for first in [true, false] {
            assert_eq!(reused.encode(&pcm, &mut packet), 160, "restart preserves CBR");
            assert_eq!(fresh.encode(&pcm, &mut other), 160);
            assert_eq!(packet, other, "earlier encoder history survives restart");
            let mut dec = crate::range::RangeDecoder::new(&packet[1..]);
            let filter = read_wire_filter(&mut dec);
            dec.bit_logp(3); // Transient flag on a 20 ms frame.
            let intra = dec.bit_logp(3);
            assert_eq!(intra, first, "wire intra flag on first={first}");
            assert_eq!(filter.gain > 0.0, !first, "wire pitch filter on first={first}");
        }
    }

    #[test]
    fn expected_loss_disables_the_voice_prefilter() {
        use crate::{Bandwidth, Encoder, EncoderConfig, FrameSize};

        // This steady cycle checks the 10% gate at the voice configuration.
        // The recovery test checks for changed packets on its own speech stream.
        let cycle = steady_cycle(200);
        let [on_at_zero, on_at_ten] = [0, 10].map(|loss| {
            let mut encoder = Encoder::new(EncoderConfig {
                channels: Channels::Mono,
                bandwidth: Bandwidth::Wide,
                frame: FrameSize::Ms20,
                bitrate: 32_000,
            });
            encoder.set_loss_percent(loss);
            let mut packet = [0; 80];
            let mut on = Vec::new();
            for frame in 0..10 {
                let pcm: [f32; MAX_FRAME] = std::array::from_fn(|i| {
                    cycle[(frame * MAX_FRAME + i) % cycle.len()]
                });
                let n = encoder.encode(&pcm, &mut packet);
                if wire_filter(&packet[1..n]).gain > 0.0 {
                    on.push(frame);
                }
            }
            on
        });
        eprintln!("voice pre-filter on at 0% {on_at_zero:?}, at 10% {on_at_ten:?}");
        assert!(!on_at_zero.is_empty(), "voice pre-filter never signalled at 0%");
        assert!(on_at_ten.is_empty(), "voice pre-filter signalled at 10% on {on_at_ten:?}");
    }

    #[test]
    fn a_steady_pitch_is_found_and_held() {
        use crate::range::RangeDecoder;
        use crate::{Bandwidth, Encoder, EncoderConfig, FrameSize};

        let cases = [
            (Bandwidth::Full, 64_000, 200_usize),
            (Bandwidth::Full, 64_000, 100),
            (Bandwidth::Wide, 32_000, 400),
            (Bandwidth::Wide, 32_000, 240),
        ];
        let signalled = cases.map(|(bandwidth, bitrate, period)| {
            let cycle = steady_cycle(period);
            let mut encoder = Encoder::new(EncoderConfig {
                channels: Channels::Mono, bandwidth, frame: FrameSize::Ms20, bitrate,
            });
            let mut packet = [0; 160];
            let mut periods = [None; 8];
            for frame in 1..=10 {
                let pcm: [f32; 960] = std::array::from_fn(|i| cycle[((frame - 1) * 960 + i) % period]);
                let len = encoder.encode(&pcm, &mut packet);
                if frame < 3 {
                    continue;
                }
                let mut dec = RangeDecoder::new(&packet[1..len]);
                if !dec.bit_logp(15) && dec.bit_logp(1) {
                    let octave = dec.uint(6);
                    periods[frame - 3] = Some(((16 << octave) + dec.bits(4 + octave) - 1) as usize);
                }
            }
            eprintln!("{bandwidth:?} {bitrate} bit/s, period {period}, frames 3–10: {periods:?}");
            periods
        });
        for ((bandwidth, _, period), periods) in cases.into_iter().zip(signalled) {
            for (i, &got) in periods.iter().enumerate() {
                let frame = i + 3;
                let got = got.unwrap_or_else(|| panic!("period {period}, frame {frame}: filter off"));
                assert!(got.abs_diff(period) <= 1, "period {period}, frame {frame}: signalled {got}");
                // For 8 kHz band-limited voice, adjacent lags at 48 kHz can correlate almost
                // equally (2,499,092 / 2,497,367 / 2,475,821 at period 400). The 0.7 test in
                // pitch.c 539–552 can select 399. run_prefilter raises the gain threshold
                // for a period change only when it exceeds 10% of the selected period.
                if bandwidth == Bandwidth::Full {
                    assert_eq!(Some(got), periods[0], "period {period}, frame {frame}: pitch changed");
                }
            }
        }
    }

    #[test]
    fn a_frame_round_trips_through_the_celt_decoder() {
        for lm in [2, 3] {
            for channels in [Channels::Mono, Channels::Stereo] {
                let size = OVERLAP << lm;
                let mut enc = CeltEncoder::new(channels);
                let mut dec = CeltDecoder::new(channels);
                let count = channels as usize;
                dec.set_stream(0, NB_BANDS, count);
                let mut seed = 1831_u32;
                let mut pcm = [0.0; 2 * MAX_FRAME];
                let mut decoded = [0.0; 2 * MAX_FRAME];
                let mut packet = [0; 159];
                for frame in 0..8 {
                    if frame == 4 {
                        enc.reset();
                        dec.reset();
                    }
                    for s in &mut pcm[..size * count] {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        *s = if (1..6).contains(&frame) {
                            (seed as i32 as f32) * (0.3 / i32::MAX as f32)
                        } else {
                            0.0
                        };
                    }
                    let bytes = packet.len();
                    let range = enc.encode(
                        &pcm[..size * count],
                        lm,
                        count,
                        NB_BANDS,
                        bytes,
                        &mut RangeEncoder::new(&mut packet),
                    );
                    dec.decode(&packet, lm, &mut decoded[..size * count])
                        .unwrap();
                    assert_eq!(
                        range,
                        dec.final_range(),
                        "LM={lm}, channels={count}, frame={frame}"
                    );
                }
            }
        }
    }
}
