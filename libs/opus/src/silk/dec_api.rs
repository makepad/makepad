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
// Ported to Rust from libopus 1.5.2 silk/dec_API.c, silk/control.h.

use super::{
    stereo::{decode_mid_only, decode_pred},
    tables_other::LBRR_FLAGS_ICDF_PTR,
    *,
};
use crate::range::RangeDecoder;

impl SilkDecoder {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(test)]
            header_end: (0, 0),
            channels: [Channel::new(), Channel::new()],
            stereo: stereo::Stereo::default(),
            channels_api: 0,
            channels_internal: 0,
            prev_mid_only: false,
        }
    }

    pub(crate) fn reset(&mut self) {
        #[cfg(test)]
        {
            self.header_end = (0, 0);
        }
        self.channels = [Channel::new(), Channel::new()];
        self.stereo = stereo::Stereo::default();
        self.prev_mid_only = false;
    }

    fn packet_header(&mut self, dec: &mut RangeDecoder<'_>, lost: LostFlag) {
        let n = self.channels_internal;
        let channels = &mut self.channels[..n];
        let mut lbrr_present = [false; 2];
        for (i, ch) in channels.iter_mut().enumerate() {
            for flag in &mut ch.params.vad_flags[..ch.frames_per_packet] {
                *flag = dec.bit_logp(1);
            }
            lbrr_present[i] = dec.bit_logp(1);
        }
        for (i, ch) in channels.iter_mut().enumerate() {
            ch.lbrr.fill(false);
            if lbrr_present[i] {
                let bits = if ch.frames_per_packet == 1 {
                    1
                } else {
                    dec.icdf(LBRR_FLAGS_ICDF_PTR[ch.frames_per_packet - 2], 8) + 1
                };
                for j in 0..ch.frames_per_packet {
                    ch.lbrr[j] = (bits >> j) & 1 != 0;
                }
            }
        }
        if lost == LostFlag::Good {
            let mut pulses = [0; MAX_FRAME_LENGTH];
            for frame in 0..channels[0].frames_per_packet {
                for i in 0..n {
                    if !channels[i].lbrr[frame] {
                        continue;
                    }
                    if n == 2 && i == 0 {
                        decode_pred(dec);
                        if !channels[1].lbrr[frame] {
                            decode_mid_only(dec);
                        }
                    }
                    let ch = &mut channels[i];
                    let coding = if frame > 0 && ch.lbrr[frame - 1] {
                        CODE_CONDITIONALLY
                    } else {
                        CODE_INDEPENDENTLY
                    };
                    ch.indices_and_pulses(dec, frame, true, coding, &mut pulses);
                }
            }
        }
    }

    /// Decode one internal frame into interleaved 48 kHz PCM. The return
    /// value counts samples per channel. A lost frame uses no entropy bits.
    pub(crate) fn decode(
        &mut self,
        control: &mut DecControl,
        lost: LostFlag,
        new_packet: bool,
        dec: &mut RangeDecoder<'_>,
        out: &mut [i16],
    ) -> Result<usize, SilkError> {
        let api = control.channels_api;
        let n = control.channels_internal;
        if !(1..=2).contains(&api) || !(1..=2).contains(&n) {
            return Err(SilkError::Internal);
        }
        let khz = match control.internal_rate {
            8000 => 8,
            12000 => 12,
            16000 => 16,
            _ => return Err(SilkError::InvalidRate),
        };
        let (count, subframes) = match control.payload_ms {
            0 | 10 => (1, 2),
            20 => (1, 4),
            40 => (2, 4),
            60 => (3, 4),
            _ => return Err(SilkError::InvalidFrameSize),
        };
        let samples = subframes * 5 * 48;
        if out.len() < samples * api {
            return Err(SilkError::InvalidFrameSize);
        }
        if new_packet {
            for ch in &mut self.channels[..n] {
                ch.decoded = 0;
            }
        } else if self.channels_internal != n
            || self.channels.iter().take(n).any(|ch| {
                ch.decoded >= count
                    || ch.frames_per_packet != count
                    || ch.params.nb_subfr != subframes
                    || ch.params.fs_khz != khz as i32
            })
        {
            return Err(SilkError::InvalidFrameSize);
        }
        if n > self.channels_internal {
            self.channels[1] = Channel::new();
        }
        let collapse =
            n == 1 && self.channels_internal == 2 && self.channels[0].params.fs_khz == khz as i32;
        if self.channels[0].decoded == 0 {
            for ch in &mut self.channels[..n] {
                ch.frames_per_packet = count;
                ch.params.nb_subfr = subframes;
                ch.set_fs(khz);
            }
        }
        if api == 2 && n == 2 && (self.channels_api == 1 || self.channels_internal == 1) {
            self.stereo.pred = [0; 2];
            self.stereo.side = [0; 2];
            self.channels[1].resampler = self.channels[0].resampler.clone();
        }
        self.channels_api = api;
        self.channels_internal = n;
        let index = self.channels[0].decoded;
        if lost != LostFlag::Lost && index == 0 {
            self.packet_header(dec, lost);
            #[cfg(test)]
            {
                self.header_end = (dec.tell_frac(), dec.rng());
            }
        }
        let mut mid_only = false;
        let mut pred = self.stereo.pred;
        if n == 2 {
            if lost == LostFlag::Good || (lost == LostFlag::Lbrr && self.channels[0].lbrr[index]) {
                pred = decode_pred(dec);
                if (lost == LostFlag::Good && !self.channels[1].params.vad_flags[index])
                    || (lost == LostFlag::Lbrr && !self.channels[1].lbrr[index])
                {
                    mid_only = decode_mid_only(dec);
                }
            }
            if !mid_only && self.prev_mid_only {
                self.channels[1].reset_prediction();
            }
        }
        let side = if lost == LostFlag::Good {
            !mid_only
        } else {
            !self.prev_mid_only
                || (n == 2 && lost == LostFlag::Lbrr && self.channels[1].lbrr[index])
        };
        let len = self.channels[0].frame;
        let mut pcm = [[0; MAX_FRAME_LENGTH + 2]; 2];
        for (i, ch) in self.channels[..n].iter_mut().enumerate() {
            if i == 0 || side {
                let coding = if index == 0 {
                    CODE_INDEPENDENTLY
                } else if lost == LostFlag::Lbrr {
                    if ch.lbrr[index - 1] {
                        CODE_CONDITIONALLY
                    } else {
                        CODE_INDEPENDENTLY
                    }
                } else if i == 1 && self.prev_mid_only {
                    1
                }
                // CODE_INDEPENDENTLY_NO_LTP_SCALING
                else {
                    CODE_CONDITIONALLY
                };
                ch.decode_frame(dec, lost, coding, &mut pcm[i][2..len + 2]);
            }
            ch.decoded += 1;
        }
        let [mid, side] = &mut pcm;
        if api == 2 && n == 2 {
            self.stereo
                .unmix(&mut mid[..len + 2], &mut side[..len + 2], pred, khz);
        } else {
            mid[..2].copy_from_slice(&self.stereo.mid);
            self.stereo.mid.copy_from_slice(&mid[len..len + 2]);
        }
        if api == 1 {
            self.channels[0]
                .resampler
                .process(&mid[1..1 + len], &mut out[..samples]);
        } else {
            let mut tmp = [0; 20 * 48];
            for i in 0..2 {
                if i == 1 && n == 1 && !collapse {
                    for pair in out[..samples * 2].chunks_exact_mut(2) {
                        pair[1] = pair[0];
                    }
                } else {
                    let src = &pcm[i.min(n - 1)][1..1 + len];
                    self.channels[i].resampler.process(src, &mut tmp[..samples]);
                    for j in 0..samples {
                        out[2 * j + i] = tmp[j];
                    }
                }
            }
        }
        let mid = &self.channels[0];
        control.prev_pitch_lag = if mid.prev_signal == TYPE_VOICED {
            mid.lag_prev * (48 / khz) as i32
        } else {
            0
        };
        if lost == LostFlag::Lost {
            for ch in &mut self.channels[..n] {
                ch.params.last_gain_index = 10;
            }
        } else {
            self.prev_mid_only = mid_only;
        }
        Ok(samples)
    }
}
