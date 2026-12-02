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

use super::bands::{anti_collapse, denormalise_bands, quant_all_bands};
use super::comb::{comb_filter, comb_filter_const, Postfilter, MIN_PERIOD};
use super::energy::{unquant_coarse_energy, unquant_energy_finalise, unquant_fine_energy};
use super::lpc::CELT_LPC_ORDER;
use super::mode::{Mode48, MAX_LM, NB_BANDS, OVERLAP};
use super::rate::{clt_compute_allocation, init_caps};
use super::tables::{SPREAD_ICDF, TAPSET_ICDF, TF_SELECT_TABLE, TRIM_ICDF};
use crate::range::{Coder, RangeDecoder};
use crate::{Channels, Error, MAX_FRAME};

pub(super) const HISTORY: usize = 2048;
pub(super) const CHANNEL_STRIDE: usize = HISTORY + OVERLAP;
const VERY_SMALL: f32 = 1e-30;
const SCALE_OUT: f32 = 1.0 / 32768.0;

fn deemphasis(history: &[f32], pcm: &mut [f32], size: usize, coef: f32, mem: &mut [f32; 2]) {
    let x = &history[HISTORY - size..];
    if pcm.len() == 2 * size {
        let (mut m0, mut m1) = (mem[0], mem[1]);
        for (j, frame) in pcm.chunks_exact_mut(2).enumerate() {
            let left = x[j] + VERY_SMALL + m0;
            let right = x[CHANNEL_STRIDE + j] + VERY_SMALL + m1;
            m0 = coef * left;
            m1 = coef * right;
            frame[0] = SCALE_OUT * left;
            frame[1] = SCALE_OUT * right;
        }
        *mem = [m0, m1];
    } else {
        let mut m = mem[0];
        for (dst, &sample) in pcm.iter_mut().zip(x) {
            let value = sample + VERY_SMALL + m;
            m = coef * value;
            *dst = SCALE_OUT * value;
        }
        mem[0] = m;
    }
}

pub(super) fn celt_synthesis(
    mode: &Mode48,
    x: &[f32],
    history: &mut [f32],
    log_e: &[f32],
    start: usize,
    end: usize,
    channels: usize,
    transient: bool,
    lm: usize,
    silence: bool,
) {
    let scale = 1 << lm;
    let size = OVERLAP * scale;
    let blocks = if transient { scale } else { 1 };
    let block_size = size / blocks;
    let shift = if transient { MAX_LM } else { MAX_LM - lm };
    let mut freq = [0.0; MAX_FRAME];
    let output_channels = history.len() / CHANNEL_STRIDE;
    for (c, memory) in history.chunks_exact_mut(CHANNEL_STRIDE).enumerate() {
        let out = &mut memory[HISTORY - size..];
        // This inverse MDCT borrows the spectrum immutably. A mono stream
        // needs only one denormalisation, even with separate overlap histories.
        if c < channels {
            denormalise_bands(
                mode,
                &x[c * size..],
                &mut freq,
                &log_e[c * NB_BANDS..],
                start..end,
                scale,
                silence,
            );
        }
        if output_channels == 1 && channels == 2 {
            let right = &mut out[OVERLAP / 2..][..size];
            denormalise_bands(
                mode,
                &x[size..],
                right,
                &log_e[NB_BANDS..],
                start..end,
                scale,
                silence,
            );
            for (left, &r) in freq.iter_mut().zip(right.iter()) {
                *left = 0.5 * *left + 0.5 * r;
            }
        }
        for b in 0..blocks {
            mode.mdct.clt_mdct_backward(
                &freq[b..],
                &mut out[b * block_size..],
                &mode.window,
                shift,
                blocks,
            );
        }
    }
}

fn tf_decode(
    start: usize,
    end: usize,
    transient: bool,
    lm: usize,
    dec: &mut RangeDecoder<'_>,
    tf: &mut [i32],
) {
    let mut budget = dec.storage() as i32 * 8;
    let mut tell = dec.tell();
    let mut logp = if transient { 2 } else { 4 };
    let reserve = lm > 0 && tell + logp + 1 <= budget;
    budget -= i32::from(reserve);
    let mut curr = false;
    let mut changed = false;
    for flag in &mut tf[start..end] {
        if tell + logp <= budget {
            curr ^= dec.bit_logp(logp as u32);
            tell = dec.tell();
            changed |= curr;
        }
        *flag = i32::from(curr);
        logp = if transient { 4 } else { 5 };
    }
    let table = &TF_SELECT_TABLE[lm][4 * usize::from(transient)..];
    let index = usize::from(changed);
    let select = reserve && table[index] != table[2 + index] && dec.bit_logp(1);
    for flag in &mut tf[start..end] {
        *flag = i32::from(table[2 * usize::from(select) + *flag as usize]);
    }
}

// The part beginning at DECODER_RESET_START in OpusCustomDecoder.
pub(super) struct FrameState {
    pub(super) rng: u32,
    error: bool,
    pub(super) loss_duration: usize,
    pub(super) skip_plc: bool,
    pub(super) last_pitch_index: usize,
    pub(super) lpc: [[f32; CELT_LPC_ORDER]; 2],
    pub(super) postfilter: Postfilter,
    old_postfilter: Postfilter,
    pub(super) prefilter_and_fold: bool,
    deemph_mem: [f32; 2],
    pub(super) old_band_e: [f32; 2 * NB_BANDS],
    old_log_e: [f32; 2 * NB_BANDS],
    old_log_e2: [f32; 2 * NB_BANDS],
    pub(super) background_log_e: [f32; 2 * NB_BANDS],
}

impl FrameState {
    fn new() -> Self {
        Self {
            rng: 0,
            error: false,
            loss_duration: 0,
            skip_plc: true,
            last_pitch_index: 0,
            lpc: [[0.0; CELT_LPC_ORDER]; 2],
            postfilter: Postfilter::default(),
            old_postfilter: Postfilter::default(),
            prefilter_and_fold: false,
            deemph_mem: [0.0; 2],
            old_band_e: [0.0; 2 * NB_BANDS],
            old_log_e: [-28.0; 2 * NB_BANDS],
            old_log_e2: [-28.0; 2 * NB_BANDS],
            background_log_e: [0.0; 2 * NB_BANDS],
        }
    }

    fn energy_after_loss(&mut self, start: usize, end: usize, lm: usize) {
        let missing = (self.loss_duration >> lm).min(10);
        let safety = match lm {
            0 => 1.5,
            1 => 0.5,
            _ => 0.0,
        };
        for c in 0..2 {
            for band in start..end {
                let j = c * NB_BANDS + band;
                let (e0, e1, e2) = (self.old_band_e[j], self.old_log_e[j], self.old_log_e2[j]);
                let safe = if e0 < e1.max(e2) {
                    let slope = (e1 - e0).max(0.5 * (e2 - e0));
                    (e0 - ((1 + missing) as f32 * slope).max(0.0)).max(-20.0)
                } else {
                    e0.min(e1).min(e2)
                };
                self.old_band_e[j] = safe - safety;
            }
        }
    }

    fn update_energy_history(
        &mut self,
        channels: usize,
        start: usize,
        end: usize,
        scale: usize,
        transient: bool,
    ) {
        if channels == 1 {
            self.old_band_e.copy_within(..NB_BANDS, NB_BANDS);
        }
        if transient {
            for (prev, &e) in self.old_log_e.iter_mut().zip(&self.old_band_e) {
                *prev = prev.min(e);
            }
        } else {
            self.old_log_e2 = self.old_log_e;
            self.old_log_e = self.old_band_e;
        }
        let increase = (self.loss_duration + scale).min(160) as f32 * 0.001;
        for (floor, &e) in self.background_log_e.iter_mut().zip(&self.old_band_e) {
            *floor = (*floor + increase).min(e);
        }
        for c in 0..2 {
            for i in (0..start).chain(end..NB_BANDS) {
                let j = c * NB_BANDS + i;
                self.old_band_e[j] = 0.0;
                self.old_log_e[j] = -28.0;
                self.old_log_e2[j] = -28.0;
            }
        }
    }
}

pub(super) fn prefilter_and_fold(history: &mut [f32], size: usize, current: Postfilter, mode: &Mode48) {
    let mut filtered = [0.0; OVERLAP];
    let filter = Postfilter {
        gain: -current.gain,
        ..current
    };
    for memory in history.chunks_exact_mut(CHANNEL_STRIDE) {
        let start = HISTORY - size;
        // With zero overlap in the comb filter only the current filter applies.
        comb_filter_const(memory, start, &mut filtered, filter);
        for i in 0..OVERLAP / 2 {
            let j = OVERLAP - 1 - i;
            memory[start + i] = mode.window[i] * filtered[j] + mode.window[j] * filtered[i];
        }
    }
}

pub(crate) struct CeltDecoder {
    mode: &'static Mode48,
    start: usize,
    end: usize,
    stream_channels: usize,
    disable_inv: bool,
    history: Box<[f32]>,
    state: FrameState,
}

impl CeltDecoder {
    pub(crate) fn new(channels: Channels) -> Self {
        Self {
            mode: Mode48::get(),
            start: 0,
            end: NB_BANDS,
            stream_channels: channels as usize,
            disable_inv: channels == Channels::Mono,
            history: vec![0.0; channels as usize * CHANNEL_STRIDE].into_boxed_slice(),
            state: FrameState::new(),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.history.fill(0.0);
        self.state = FrameState::new();
    }

    pub(crate) fn set_stream(&mut self, start: usize, end: usize, channels: usize) {
        self.set_start_band(start);
        self.end = end;
        self.stream_channels = channels;
    }

    pub(crate) fn set_start_band(&mut self, start: usize) {
        self.start = start;
    }

    pub(crate) fn final_range(&self) -> u32 {
        self.state.rng
    }

    pub(crate) fn conceal(&mut self, lm: usize, pcm: &mut [f32]) {
        super::plc::celt_decode_lost(
            self.mode, &mut self.state, &mut self.history, self.start, self.end, lm,
        );
        deemphasis(
            &self.history, pcm, OVERLAP << lm, self.mode.preemph[0], &mut self.state.deemph_mem,
        );
    }

    pub(crate) fn decode(&mut self, data: &[u8], lm: usize, pcm: &mut [f32]) -> Result<(), Error> {
        self.decode_with(&mut RangeDecoder::new(data), data.len(), lm, pcm)
    }

    /// Continue the packet's entropy stream at the first CELT symbol.
    pub(crate) fn decode_with(
        &mut self, dec: &mut RangeDecoder<'_>, len: usize, lm: usize, pcm: &mut [f32],
    ) -> Result<(), Error> {
        if len <= 1 {
            self.conceal(lm, pcm);
            return Ok(());
        }
        let (start, end, channels) = (self.start, self.end, self.stream_channels);
        let scale = 1 << lm;
        let size = OVERLAP * scale;
        let st = &mut self.state;
        if st.loss_duration == 0 {
            st.skip_plc = false;
        }
        if channels == 1 {
            let (left, right) = st.old_band_e.split_at_mut(NB_BANDS);
            for (l, &r) in left.iter_mut().zip(right.iter()) {
                *l = l.max(r);
            }
        }
        let bits = len as i32 * 8;
        let mut tell = dec.tell();
        let silence = tell >= bits || (tell == 1 && dec.bit_logp(15));
        if silence {
            tell = bits;
            dec.add_to_nbits_total(tell - dec.tell());
        }
        let mut next = Postfilter::default();
        if start == 0 && tell + 16 <= bits {
            if dec.bit_logp(1) {
                let octave = dec.uint(6);
                next.period = ((16 << octave) + dec.bits(4 + octave) - 1) as usize;
                let qg = dec.bits(3);
                if dec.tell() + 2 <= bits {
                    next.tapset = dec.icdf(&TAPSET_ICDF, 2);
                }
                next.gain = 0.09375 * (qg + 1) as f32;
            }
            tell = dec.tell();
        }
        let mut transient = false;
        if lm > 0 && tell + 3 <= bits {
            transient = dec.bit_logp(3);
            tell = dec.tell();
        }
        let intra = tell + 3 <= bits && dec.bit_logp(3);
        if !intra && st.loss_duration != 0 {
            st.energy_after_loss(start, end, lm);
        }
        unquant_coarse_energy(
            start,
            end,
            &mut st.old_band_e,
            intra,
            dec,
            channels,
            lm,
        );
        let mut tf = [0; NB_BANDS];
        tf_decode(start, end, transient, lm, dec, &mut tf);
        let spread = if dec.tell() + 4 <= bits {
            dec.icdf(&SPREAD_ICDF, 5)
        } else {
            2
        };
        let caps = init_caps(self.mode, lm, channels);
        let mut offsets = [0; NB_BANDS];
        let mut remaining = bits << 3;
        let mut logp = 6;
        let mut used = dec.tell_frac() as i32;
        for i in start..end {
            let width = (channels as i32 * self.mode.width(i)) << lm;
            let quanta = (width << 3).min(48.max(width));
            let mut loop_logp = logp;
            while used + (loop_logp << 3) < remaining && offsets[i] < caps[i] {
                let boost = dec.bit_logp(loop_logp as u32);
                used = dec.tell_frac() as i32;
                if !boost {
                    break;
                }
                offsets[i] += quanta;
                remaining -= quanta;
                loop_logp = 1;
            }
            if offsets[i] > 0 {
                logp = (logp - 1).max(2);
            }
        }
        let trim = if used + 48 <= remaining {
            dec.icdf(&TRIM_ICDF, 7) as i32
        } else {
            5
        };
        let available = (bits << 3) - dec.tell_frac() as i32 - 1;
        let reserve = if transient && lm >= 2 && available >= ((lm as i32 + 2) << 3) {
            8
        } else {
            0
        };
        let alloc = clt_compute_allocation(
            self.mode,
            start,
            end,
            &offsets,
            &caps,
            trim,
            0,
            false,
            available - reserve,
            channels,
            lm,
            Coder::Dec(dec),
            0,
            0,
        );
        unquant_fine_energy(
            start,
            end,
            &mut st.old_band_e,
            &alloc.fine_quant,
            dec,
            channels,
        );
        for memory in self.history.chunks_exact_mut(CHANNEL_STRIDE) {
            memory.copy_within(size.., 0);
        }
        let mut x = [0.0; 2 * MAX_FRAME];
        let mut masks = [0; 2 * NB_BANDS];
        let (left, right) = x[..size * channels].split_at_mut(size);
        let right = if channels == 2 { Some(right) } else { None };
        quant_all_bands(
            self.mode,
            start..end,
            left,
            right,
            &mut masks,
            &[],
            &alloc.pulses,
            transient,
            spread,
            alloc.dual_stereo,
            alloc.intensity,
            &tf,
            (bits << 3) - reserve,
            alloc.balance,
            Coder::Dec(dec),
            lm,
            alloc.coded_bands,
            &mut st.rng,
            self.disable_inv,
            true,
        );
        let anti = reserve > 0 && dec.bits(1) != 0;
        unquant_energy_finalise(
            start,
            end,
            &mut st.old_band_e,
            &alloc.fine_quant,
            &alloc.fine_priority,
            bits - dec.tell(),
            dec,
            channels,
        );
        if anti {
            anti_collapse(
                self.mode,
                &mut x,
                &masks,
                lm,
                channels,
                size,
                start..end,
                &st.old_band_e,
                &st.old_log_e,
                &st.old_log_e2,
                &alloc.pulses,
                st.rng,
            );
        }
        if silence {
            st.old_band_e[..channels * NB_BANDS].fill(-28.0);
        }
        if st.prefilter_and_fold {
            prefilter_and_fold(&mut self.history, size, st.postfilter, self.mode);
        }
        celt_synthesis(
            self.mode,
            &x,
            &mut self.history,
            &st.old_band_e,
            start,
            end,
            channels,
            transient,
            lm,
            silence,
        );
        st.postfilter.period = st.postfilter.period.max(MIN_PERIOD);
        st.old_postfilter.period = st.old_postfilter.period.max(MIN_PERIOD);
        for memory in self.history.chunks_exact_mut(CHANNEL_STRIDE) {
            let pos = HISTORY - size;
            comb_filter(
                memory,
                pos,
                OVERLAP,
                st.old_postfilter,
                st.postfilter,
                &self.mode.window,
            );
            if lm != 0 {
                comb_filter(
                    memory,
                    pos + OVERLAP,
                    size - OVERLAP,
                    st.postfilter,
                    next,
                    &self.mode.window,
                );
            }
        }
        st.old_postfilter = if lm == 0 { st.postfilter } else { next };
        st.postfilter = next;
        st.update_energy_history(channels, start, end, scale, transient);
        st.rng = dec.rng();
        deemphasis(
            &self.history,
            pcm,
            size,
            self.mode.preemph[0],
            &mut st.deemph_mem,
        );
        st.loss_duration = 0;
        st.prefilter_and_fold = false;
        if dec.tell() > bits {
            return Err(Error::BadPacket);
        }
        st.error |= dec.error();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn celt_concealment_keeps_the_frame_count() {
        use crate::{Bandwidth, Encoder, EncoderConfig, FrameSize};

        for channels in [Channels::Mono, Channels::Stereo] {
            let count = channels as usize;
            for lm in 0..=MAX_LM {
                let mut enc = Encoder::new(EncoderConfig {
                    channels,
                    bandwidth: Bandwidth::Full,
                    frame: FrameSize::Ms20,
                    bitrate: 64_000,
                });
                let mut dec = CeltDecoder::new(channels);
                let mut seed = 0x3271_a013u32;
                let mut packet = [0; 160];
                let mut pcm = [0.0; 2 * MAX_FRAME];
                for frame in 0..3 {
                    if frame == 2 {
                        let len = count * (OVERLAP << lm);
                        pcm.fill(f32::NAN);
                        dec.decode(&[0][..lm % 2], lm, &mut pcm[..len]).unwrap();
                        assert!(pcm[..len].iter().all(|s| s.is_finite()), "concealed LM {lm}");
                        assert!(pcm[len..].iter().all(|s| s.is_nan()), "output length at LM {lm}");
                    }
                    for s in &mut pcm[..count * MAX_FRAME] {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        *s = seed as i32 as f32 * (0.3 / i32::MAX as f32);
                    }
                    let bytes = enc.encode(&pcm[..count * MAX_FRAME], &mut packet);
                    let toc = crate::packet::toc(packet[0]);
                    dec.set_stream(0, NB_BANDS, 1 + usize::from(toc.stereo));
                    dec.decode(&packet[1..bytes], MAX_LM, &mut pcm[..count * MAX_FRAME]).unwrap();
                    assert!(pcm[..count * MAX_FRAME].iter().all(|s| s.is_finite()));
                    assert_eq!(dec.final_range(), enc.final_range(), "{channels:?}, LM {lm}, frame {frame}");
                }
            }
        }
    }

    #[test]
    fn noise_concealment_decays_each_coded_band() {
        use crate::{Bandwidth, Encoder, EncoderConfig, FrameSize, RATE};

        for (channels, bandwidth, bitrate, end) in [
            (Channels::Mono, Bandwidth::Wide, 32_000, 17),
            (Channels::Stereo, Bandwidth::Full, 64_000, NB_BANDS),
        ] {
            let config = EncoderConfig { channels, bandwidth, bitrate, frame: FrameSize::Ms20 };
            let mut encoder = Encoder::new(config);
            let mut decoder = CeltDecoder::new(channels);
            let count = channels as usize;
            let mut buffer = [0.0; 2 * MAX_FRAME];
            let pcm = &mut buffer[..count * MAX_FRAME];
            let mut packet = [0; 160];
            for frame in 0..50 {
                for (i, sample) in pcm.chunks_exact_mut(count).enumerate() {
                    let phase = std::f64::consts::TAU * 440.0 * (frame * MAX_FRAME + i) as f64 / f64::from(RATE);
                    sample.fill((0.4 * phase.sin()) as f32);
                }
                let bytes = encoder.encode(pcm, &mut packet);
                let toc = crate::packet::toc(packet[0]);
                assert_eq!(toc.bandwidth, bandwidth);
                decoder.set_stream(0, end, 1 + usize::from(toc.stereo));
                decoder.decode(&packet[1..bytes], MAX_LM, pcm).unwrap();
            }
            for _ in 1..=5 {
                decoder.conceal(MAX_LM, pcm);
            }
            for frame in 6..=10 {
                let before = decoder.state.old_band_e;
                let floor = decoder.state.background_log_e;
                decoder.conceal(MAX_LM, pcm);
                for c in 0..count {
                    for band in decoder.start..decoder.end {
                        let i = c * NB_BANDS + band;
                        assert_eq!(decoder.state.old_band_e[i], (before[i] - 0.5).max(floor[i]),
                            "{channels:?}, concealed frame {frame}, channel {c}, band {band}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_silence_frame_decodes_to_zeros() {
        let mut bytes = [0; 8];
        let mut enc = crate::range::RangeEncoder::new(&mut bytes);
        enc.bit_logp(true, 15);
        let final_range = enc.rng();
        enc.done();
        let mut decoder = CeltDecoder::new(Channels::Stereo);
        let mut pcm = [f32::NAN; 2 * MAX_FRAME];
        for stream_channels in [2, 1] {
            decoder.reset();
            assert_eq!(decoder.final_range(), 0);
            decoder.set_stream(0, NB_BANDS, stream_channels);
            decoder.decode(&bytes, MAX_LM, &mut pcm).unwrap();
            assert_eq!(decoder.final_range(), final_range);
            // The float reference adds VERY_SMALL even on digital silence.
            let mut mem = 0.0;
            for pair in pcm.chunks_exact(2) {
                let sample = VERY_SMALL + mem;
                assert_eq!(pair, [sample * SCALE_OUT; 2]);
                mem = decoder.mode.preemph[0] * sample;
            }
        }
    }

    #[test]
    fn comb_and_deemphasis_basics() {
        let mode = Mode48::get();
        let mut x = std::array::from_fn::<_, 256, _>(|i| (i as i32 - 137) as f32);
        let original = x;
        let off = Postfilter::default();
        comb_filter(&mut x, OVERLAP, OVERLAP, off, off, &mode.window);
        assert_eq!(x, original);
        let mut separate = [0.0; OVERLAP];
        comb_filter_const(&x, OVERLAP, &mut separate, off);
        assert_eq!(separate, original[OVERLAP..2 * OVERLAP]);

        let mut history = [0.0; 2 * CHANNEL_STRIDE];
        let size = 12;
        history[HISTORY - size] = 1.0;
        history[CHANNEL_STRIDE + HISTORY - size] = -1.0;
        let coef = mode.preemph[0];
        for channels in 1..=2 {
            let mut pcm = [0.0; 24];
            let mut mem = [0.0; 2];
            deemphasis(&history, &mut pcm[..size * channels], size, coef, &mut mem);
            let mut expected = SCALE_OUT;
            for frame in pcm[..size * channels].chunks_exact(channels) {
                assert_eq!(frame[0], expected);
                if channels == 2 {
                    assert_eq!(frame[1], -expected);
                }
                expected *= coef;
            }
        }
    }

    #[test]
    fn transient_synthesis_preserves_channel_mapping() {
        use crate::range::RangeEncoder;

        let mut data = [0; 4];
        let mut enc = RangeEncoder::new(&mut data);
        enc.bit_logp(true, 2); // First transient band toggles its TF flag.
        enc.bit_logp(true, 1); // Select the second TF resolution.
        enc.done();
        let mut tf = [0; NB_BANDS];
        tf_decode(0, 1, true, 2, &mut RangeDecoder::new(&data), &mut tf);
        assert_eq!(tf[0], -1);

        let mode = Mode48::get();
        let size = OVERLAP << 2;
        let mut x = [0.0; 2 * MAX_FRAME];
        x[0] = 1.0;
        x[size] = -1.0;
        let energy = [0.0; 2 * NB_BANDS];
        let mut history = [0.0; 2 * CHANNEL_STRIDE];
        celt_synthesis(mode, &x, &mut history, &energy, 0, 1, 1, true, 2, false);
        let (left, right) = history.split_at_mut(CHANNEL_STRIDE);
        assert!(left.iter().any(|&s| s != 0.0));
        assert_eq!(left, right);
        left.fill(0.0);
        celt_synthesis(mode, &x, left, &energy, 0, 1, 2, true, 2, false);
        assert!(
            left.iter().all(|&s| s == 0.0),
            "opposite channels must cancel"
        );
    }
}
