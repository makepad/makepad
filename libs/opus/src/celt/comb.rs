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
// Ported to Rust from libopus 1.5.2 celt/celt.c.

pub(super) const MIN_PERIOD: usize = 15;
const GAINS: [[f32; 3]; 3] = [
    [0.3066406250, 0.2170410156, 0.1296386719],
    [0.4638671875, 0.2680664062, 0.0],
    [0.7998046875, 0.1000976562, 0.0],
];

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Postfilter {
    pub period: usize,
    pub gain: f32,
    pub tapset: usize,
}

impl Postfilter {
    fn taps(self) -> [f32; 3] {
        GAINS[self.tapset].map(|g| self.gain * g)
    }
}

// Accumulate from the original sample to retain the float addition order.
fn add_taps(sample: f32, x: &[f32], center: usize, taps: [f32; 3]) -> f32 {
    sample
        + taps[0] * x[center]
        + taps[1] * (x[center + 1] + x[center - 1])
        + taps[2] * (x[center + 2] + x[center - 2])
}

// Separate destination for prefilter_and_fold (no window or feedback).
pub(super) fn comb_filter_const(x: &[f32], start: usize, out: &mut [f32], filter: Postfilter) {
    if filter.gain == 0.0 {
        out.copy_from_slice(&x[start..start + out.len()]);
        return;
    }
    let period = filter.period.max(MIN_PERIOD);
    let taps = filter.taps();
    for (i, dst) in (start..).zip(out) {
        *dst = add_taps(x[i], x, i - period, taps);
    }
}

pub(super) fn comb_filter(
    x: &mut [f32],
    start: usize,
    len: usize,
    old: Postfilter,
    new: Postfilter,
    window: &[f32],
) {
    if old.gain == 0.0 && new.gain == 0.0 {
        return;
    }
    let old_period = old.period.max(MIN_PERIOD);
    let new_period = new.period.max(MIN_PERIOD);
    let old_taps = old.taps();
    let new_taps = new.taps();
    let window = if old_period == new_period && old.gain == new.gain && old.tapset == new.tapset {
        &[][..]
    } else {
        window
    };
    for (i, w) in (start..).zip(window) {
        let f = w * w;
        let sample = add_taps(x[i], x, i - old_period, old_taps.map(|g| (1.0 - f) * g));
        x[i] = add_taps(sample, x, i - new_period, new_taps.map(|g| f * g));
    }
    if new.gain != 0.0 {
        for i in start + window.len()..start + len {
            x[i] = add_taps(x[i], x, i - new_period, new_taps);
        }
    }
}
