/* Copyright (c) 2010-2011 Xiph.Org Foundation, Skype Limited
   Written by Jean-Marc Valin and Koen Vos */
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
/* Copyright (c) 2011 Xiph.Org Foundation
   Written by Jean-Marc Valin */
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
// Ported to Rust from libopus 1.5.2 src/opus_encoder.c and src/repacketizer.c.

use crate::celt::encoder::CeltEncoder;
use crate::celt::mode::{Mode48, OVERLAP};
use crate::celt::vq::celt_inner_prod;
use crate::range::RangeEncoder;
use crate::{Bandwidth, Channels, FrameSize, Mode, MAX_FRAME, RATE};

#[derive(Clone, Copy, Debug)]
pub struct EncoderConfig {
    pub channels: Channels,
    pub bandwidth: Bandwidth,
    pub frame: FrameSize,
    pub bitrate: u32,
}

/// Restricted-low-delay, constant-bitrate Opus encoder at 48 kHz.
pub struct Encoder {
    config: EncoderConfig,
    celt: CeltEncoder,
    mode: Mode,
    bandwidth: Bandwidth,
    stream_channels: Channels,
    range: u32,
    hp_mem: [f32; 2],
    delay_buffer: [f32; 2 * (RATE as usize / 100)],
    stereo_width_q14: i32,
}

// OPUS_SET_COMPLEXITY(6): the reference skips tonality analysis and leaves
// analysis_info.valid zero. Its CELT pitch and two-pass energy gates are on.
const COMPLEXITY: i32 = 6;

fn compute_equiv_rate(
    bitrate: i32,
    channels: Channels,
    frame_rate: i32,
    mode: Option<Mode>,
    complexity: i32,
    loss_rate: u8,
) -> i32 {
    let mut equiv = bitrate - (40 * channels as i32 + 20) * (frame_rate - 50);
    equiv -= equiv / 12;
    equiv = equiv * (90 + complexity) / 100;
    match mode {
        None => {
            let loss = i32::from(loss_rate);
            equiv - equiv * loss / (12 * loss + 20)
        }
        Some(Mode::Celt) => equiv, // At this level CELT has no low-complexity penalty.
        Some(_) => unreachable!("restricted low delay selects CELT"),
    }
}

fn gen_toc(mode: Mode, bandwidth: Bandwidth, channels: Channels, frame: FrameSize) -> u8 {
    let period = match frame {
        FrameSize::Ms10 => 2,
        FrameSize::Ms20 => 3,
    };
    let toc = match mode {
        Mode::Celt => {
            let band = match bandwidth {
                Bandwidth::Narrow | Bandwidth::Medium => 0,
                Bandwidth::Wide => 1,
                Bandwidth::SuperWide => 2,
                Bandwidth::Full => 3,
            };
            0x80 | (band << 5) | (period << 3)
        }
        Mode::Hybrid => 0x60 | (u8::from(bandwidth == Bandwidth::Full) << 4) | ((period - 2) << 3),
        Mode::Silk => unreachable!("restricted low delay initializes in hybrid and codes in CELT"),
    };
    toc | (u8::from(channels == Channels::Stereo) << 2)
}

fn dc_reject(pcm: &[f32], out: &mut [f32], channels: usize, mem: &mut [f32; 2]) {
    let coef = 6.3 * 3.0 / RATE as f32;
    let coef2 = 1.0 - coef;
    for c in 0..channels {
        let mut m = mem[c];
        for (&x, y) in pcm[c..]
            .iter()
            .step_by(channels)
            .zip(out[c..].iter_mut().step_by(channels))
        {
            *y = x - m;
            m = coef * x + 1e-30 + coef2 * m;
        }
        mem[c] = m;
    }
    let energy = celt_inner_prod(out, out);
    if !(energy < 1e9) {
        out.fill(0.0);
        mem.fill(0.0);
    }
}

fn stereo_fade(pcm: &mut [f32], old_q14: i32, new_q14: i32) {
    let old = 1.0 - old_q14 as f32 / 16384.0;
    let new = 1.0 - new_q14 as f32 / 16384.0;
    let window = &Mode48::get().window;
    for (i, pair) in pcm.chunks_exact_mut(2).enumerate() {
        let gain = if i < OVERLAP {
            let w = window[i] * window[i];
            w * new + (1.0 - w) * old
        } else {
            new
        };
        let diff = gain * (0.5 * (pair[0] - pair[1]));
        pair[0] -= diff;
        pair[1] += diff;
    }
}

impl Encoder {
    /// Construct an encoder. Medium bandwidth is SILK-only. Bitrate must be positive.
    pub fn new(config: EncoderConfig) -> Self {
        assert_ne!(config.bandwidth, Bandwidth::Medium);
        let mut encoder = Self {
            config,
            celt: CeltEncoder::new(config.channels),
            mode: Mode::Hybrid,
            bandwidth: Bandwidth::Full,
            stream_channels: config.channels,
            range: 0,
            hp_mem: [0.0; 2],
            delay_buffer: [0.0; 2 * (RATE as usize / 100)],
            stereo_width_q14: 16384,
        };
        encoder.set_bitrate(config.bitrate);
        encoder
    }

    pub fn reset(&mut self) {
        self.celt.reset();
        self.mode = Mode::Hybrid;
        self.bandwidth = Bandwidth::Full;
        self.stream_channels = self.config.channels;
        self.range = 0;
        self.hp_mem.fill(0.0);
        self.delay_buffer.fill(0.0);
        self.stereo_width_q14 = 16384;
    }

    /// Join a running decoder using the preceding 120 interleaved frames.
    /// The next CELT frame codes its energies intra and disables the pitch filter.
    pub fn restart_from(&mut self, tail: &[f32]) {
        assert_eq!(tail.len(), OVERLAP * self.config.channels as usize);
        self.reset();
        self.celt.prefill(tail, self.end_band());
    }

    fn end_band(&self) -> usize {
        match self.config.bandwidth {
            Bandwidth::Narrow => 13,
            Bandwidth::Wide => 17,
            Bandwidth::SuperWide => 19,
            Bandwidth::Full => 21,
            Bandwidth::Medium => unreachable!(),
        }
    }

    /// CBR packet size including TOC. With frame_rate12 = 12 × 48000 / frame,
    /// round (12 × bitrate / 8) / frame_rate12 to the nearest byte, in 1..=1276.
    pub fn packet_bytes(&self) -> usize {
        let frame_rate12 = 12 * RATE / self.config.frame as u32;
        ((12 * self.config.bitrate / 8 + frame_rate12 / 2) / frame_rate12).clamp(1, 1276) as usize
    }

    /// Request a positive rate. Opus clamps it to 500..=300000 × input channels.
    pub fn set_bitrate(&mut self, bps: u32) {
        assert!(bps > 0, "Opus bitrate must be positive");
        self.config.bitrate = bps.clamp(500, 300_000 * self.config.channels as u32);
    }

    /// Set the expected packet loss percentage, clamped to 100. Survives reset.
    pub fn set_loss_percent(&mut self, percent: u8) {
        self.celt.loss_rate = percent.min(100);
    }

    /// Encode one interleaved frame without allocating. The output must be nonempty.
    /// A short output reduces the CBR budget. A one- or two-byte budget requests PLC.
    pub fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> usize {
        let config = self.config;
        let channels = config.channels as usize;
        let size = config.frame as usize;
        assert_eq!(pcm.len(), size * channels);
        assert!(!out.is_empty());
        let bytes = self.packet_bytes().min(out.len());
        let frame_rate = RATE as i32 / size as i32;
        let bitrate = bytes as i32 * frame_rate * 8;
        if bytes < 3 {
            // The early return uses the last mode, bandwidth and channel count.
            let toc = gen_toc(
                self.mode,
                self.bandwidth,
                self.stream_channels,
                config.frame,
            );
            out[0] = toc;
            if bytes == 2 {
                // opus_packet_pad rewrites the empty frame as code 3, count 1.
                out[0] |= 3;
                out[1] = 1;
            }
            self.range = 0;
            return bytes;
        }

        // With invalid analysis and automatic signal type, voice_est is 48.
        let equiv = compute_equiv_rate(
            bitrate,
            config.channels,
            frame_rate,
            None,
            COMPLEXITY,
            self.celt.loss_rate,
        );
        let mut threshold = 17000 + ((48 * 48 * (19000 - 17000)) >> 14);
        threshold += if self.stream_channels == Channels::Stereo {
            -1000
        } else {
            1000
        };
        self.stream_channels = if config.channels == Channels::Stereo && equiv > threshold {
            Channels::Stereo
        } else {
            Channels::Mono
        };
        self.mode = Mode::Celt;
        self.bandwidth = config.bandwidth;
        let equiv = compute_equiv_rate(
            bitrate,
            self.stream_channels,
            frame_rate,
            Some(self.mode),
            COMPLEXITY,
            self.celt.loss_rate,
        );

        let mut filtered = [0.0; 2 * MAX_FRAME];
        let filtered = &mut filtered[..pcm.len()];
        dc_reject(pcm, filtered, channels, &mut self.hp_mem);
        // Restricted low delay has no leading delay compensation. Both frame
        // sizes cover the entire 10 ms history, updated before the stereo fade.
        let history = channels * (RATE as usize / 100);
        self.delay_buffer[..history].copy_from_slice(&filtered[filtered.len() - history..]);
        if config.channels == Channels::Stereo {
            let width = if equiv > 32000 {
                16384
            } else if equiv < 16000 {
                0
            } else {
                16384 - 2048 * (32000 - equiv) / (equiv - 14000)
            };
            if width < 16384 || self.stereo_width_q14 < 16384 {
                stereo_fade(filtered, self.stereo_width_q14, width);
                self.stereo_width_q14 = width;
            }
        }

        let payload = bytes - 1;
        let mut enc = RangeEncoder::new(&mut out[1..bytes]);
        enc.shrink(payload);
        self.range = self.celt.encode(
            filtered,
            (size / OVERLAP).ilog2() as usize,
            self.stream_channels as usize,
            self.end_band(),
            payload,
            &mut enc,
        );
        out[0] = gen_toc(
            self.mode,
            self.bandwidth,
            self.stream_channels,
            config.frame,
        );
        bytes
    }

    /// Final arithmetic-coder range of the last packet, or zero for a PLC request.
    pub fn final_range(&self) -> u32 {
        self.range
    }
}

#[cfg(test)]
#[path = "../../audio_encode/tests/common/mod.rs"]
mod test_signals;

#[cfg(test)]
#[test]
fn expected_loss_affects_channel_selection_and_survives_reset() {
    let mut encoder = Encoder::new(EncoderConfig {
        channels: Channels::Stereo,
        bandwidth: Bandwidth::Full,
        frame: FrameSize::Ms20,
        bitrate: 20_000,
    });
    let mut packet = [0; 50];
    // At 20 kbit/s the equivalent rate is 17600. The unknown-mode loss
    // adjustment gives 16343 at 10% and 16158 at 100%, straddling the
    // initial stereo threshold of 16281. The width calculation still uses 17600.
    for (loss, stored, toc) in [
        (0, 0, 0xfc),
        (10, 10, 0xfc),
        (100, 100, 0xf8),
        (255, 100, 0xf8),
    ] {
        encoder.set_loss_percent(loss);
        encoder.reset();
        assert_eq!(encoder.celt.loss_rate, stored, "loss setting after reset");
        assert_eq!(encoder.encode(&[0.; 2 * MAX_FRAME], &mut packet), 50);
        assert_eq!(packet[0], toc, "stream channels at {loss}% loss");
        assert_eq!(
            encoder.stereo_width_q14, 8192,
            "CELT stereo width at {loss}% loss"
        );
    }

    // Read the short-block and filter decisions at each rung, including the drain packet.
    const EVENT_FRAMES: [usize; 12] = [0, 1, 8, 12, 13, 16, 24, 25, 26, 33, 41, 50];
    let music = test_signals::music(RATE, 2, 1.0);
    let drain = [0.0; 2 * MAX_FRAME];
    let mut packet = [0; 320];
    let [short_48k, _, _, short_128k] = [48_000, 64_000, 96_000, 128_000].map(|bitrate| {
        encoder.set_bitrate(bitrate);
        encoder.set_loss_percent(0);
        encoder.reset();
        let mut short = Vec::new();
        let mut previous_period = None;
        for (frame, input) in music.chunks_exact(drain.len()).chain([&drain[..]]).enumerate() {
            let len = encoder.encode(input, &mut packet);
            assert_eq!(packet[0], 0xfc);
            let mut dec = crate::range::RangeDecoder::new(&packet[1..len]);
            if dec.bit_logp(15) {
                previous_period = None;
                continue;
            }
            let period = if dec.bit_logp(1) {
                let octave = dec.uint(6);
                let period = (16 << octave) + dec.bits(4 + octave) - 1;
                dec.bits(3);
                dec.icdf(&crate::celt::tables::TAPSET_ICDF, 2);
                Some(period)
            } else {
                None
            };
            if dec.bit_logp(3) {
                short.push(frame);
                // A filter change is necessary for an extra short frame, but a weak
                // condition here: most periods change, and even 16 jumps over 10%
                // stay long. Which extra frames turn short can vary with the search.
                if !EVENT_FRAMES.contains(&frame) {
                    assert_ne!(period, previous_period,
                        "{bitrate} bit/s, extra short frame {frame} has the same wire filter");
                }
            }
            previous_period = period;
        }
        for frame in EVENT_FRAMES {
            assert!(short.contains(&frame), "{bitrate} bit/s, music event frame {frame} stayed long");
        }
        short
    });
    assert_eq!(short_48k, short_128k, "music short frames at 48 and 128 kbit/s");
}
