/* Copyright (c) 2010 Xiph.Org Foundation, Skype Limited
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
/* Copyright (c) 2011-2013 Xiph.Org Foundation
   Written by Gregory Maxwell */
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
// Ported to Rust from libopus 1.5.2 src/opus_decoder.c and tests/test_opus_decode.c.

use crate::celt::decoder::CeltDecoder;
use crate::celt::mode::{Mode48, OVERLAP};
use crate::range::RangeDecoder;
use crate::silk::{DecControl, LostFlag, SilkDecoder};
use crate::{packet, Bandwidth, Channels, Error, Mode, MAX_FRAME};

const FIVE_MS: usize = 2 * OVERLAP;
const TEN_MS: usize = 4 * OVERLAP;

/// Stateful Opus decoder for 48 kHz SILK, hybrid and CELT output.
pub struct Decoder {
    channels: Channels,
    celt: CeltDecoder,
    silk: SilkDecoder,
    control: DecControl,
    frame_size: usize,
    // The last accepted TOC can differ from the synthesis mode after DTX or loss.
    mode: Option<Mode>,
    prev_mode: Option<Mode>,
    prev_redundancy: bool,
    range_final: u32,
    silk_pcm: [i16; 2 * 3 * MAX_FRAME],
    // A transition uses either concealed audio or a redundant CELT frame.
    transition: [f32; 2 * FIVE_MS],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Redundancy {
    None,
    CeltToSilk,
    SilkToCelt,
}

fn add_silk(samples: &[i16], pcm: &mut [f32]) {
    for (out, &sample) in pcm.iter_mut().zip(samples) {
        *out += f32::from(sample) * (1.0 / 32768.0);
    }
}

// The squared CELT overlap window at the API's 48 kHz sampling rate.
fn smooth_fade(from: &[f32], to: &mut [f32], channels: usize) {
    for ((from, to), window) in from.chunks_exact(channels)
        .zip(to.chunks_exact_mut(channels))
        .zip(Mode48::get().window.iter())
    {
        let w = window * window;
        for (&old, new) in from.iter().zip(to) {
            *new = w * *new + (1.0 - w) * old;
        }
    }
}

fn fade_from_transition(transition: &[f32], pcm: &mut [f32], channels: usize) {
    let half = OVERLAP * channels;
    if pcm.len() > half {
        pcm[..half].copy_from_slice(&transition[..half]);
        smooth_fade(&transition[half..], &mut pcm[half..2 * half], channels);
    } else {
        smooth_fade(transition, pcm, channels);
    }
}

impl Decoder {
    /// Output uses the requested interleaved channels. Mono is duplicated for
    /// stereo output and stereo is mixed down for mono output.
    pub fn new(channels: Channels) -> Self {
        Self {
            channels,
            celt: CeltDecoder::new(channels),
            silk: SilkDecoder::new(),
            control: DecControl {
                channels_api: channels as usize,
                channels_internal: 0,
                internal_rate: 0,
                payload_ms: 0,
                prev_pitch_lag: 0,
            },
            frame_size: OVERLAP,
            mode: None,
            prev_mode: None,
            prev_redundancy: false,
            range_final: 0,
            silk_pcm: [0; 2 * 3 * MAX_FRAME],
            transition: [0.0; 2 * FIVE_MS],
        }
    }

    /// Clear the synthesis, prediction and range history for a new stream.
    pub fn reset(&mut self) {
        self.celt.reset();
        self.silk.reset();
        self.frame_size = OVERLAP;
        self.mode = None;
        self.prev_mode = None;
        self.prev_redundancy = false;
        self.range_final = 0;
    }

    fn silk_frame(
        &mut self, frames: usize, lost: LostFlag, dec: &mut RangeDecoder<'_>,
    ) -> Result<(), Error> {
        let channels = self.channels as usize;
        self.control.payload_ms = (frames.max(TEN_MS) / 48) as u32;
        let mut done = 0;
        while done < frames {
            match self.silk.decode(
                &mut self.control, lost, done == 0, dec, &mut self.silk_pcm[done * channels..],
            ) {
                Ok(n) => done += n,
                Err(_) if lost != LostFlag::Good => {
                    // A SILK concealment or LBRR error supplies silence.
                    self.silk_pcm[done * channels..frames * channels].fill(0);
                    break;
                }
                Err(_) => return Err(Error::BadPacket),
            }
        }
        Ok(())
    }

    // One iteration of opus_decode_frame(NULL). A short request can use only
    // part of a 10 ms SILK PLC frame, while CELT requires a power-of-two size.
    fn conceal_piece(&mut self, pcm: &mut [f32]) -> usize {
        let channels = self.channels as usize;
        let available = (pcm.len() / channels).min(self.frame_size);
        let mode = if self.prev_redundancy { Some(Mode::Celt) } else { self.prev_mode };
        let Some(mode) = mode else {
            pcm[..available * channels].fill(0.0);
            return available;
        };
        let frames = match available.min(MAX_FRAME) {
            n if n > TEN_MS && n < MAX_FRAME => TEN_MS,
            n if mode != Mode::Silk && n > FIVE_MS && n < TEN_MS => FIVE_MS,
            n => n,
        };
        let piece = &mut pcm[..frames * channels];
        if mode != Mode::Celt {
            let mut empty = RangeDecoder::new(&[]);
            let _ = self.silk_frame(frames, LostFlag::Lost, &mut empty);
        }
        self.celt.set_start_band(if mode == Mode::Celt { 0 } else { 17 });
        if mode == Mode::Silk {
            piece.fill(0.0);
        } else {
            self.celt.conceal((frames / OVERLAP).ilog2() as usize, piece);
        }
        if mode != Mode::Celt {
            add_silk(&self.silk_pcm, piece);
        }
        self.range_final = 0;
        self.prev_mode = Some(mode);
        self.prev_redundancy = false;
        frames
    }

    fn loss_output<'a>(&self, frames: usize, out: &'a mut [f32]) -> &'a mut [f32] {
        let channels = self.channels as usize;
        assert!(frames > 0 && frames % OVERLAP == 0, "expected a positive multiple of 120 frames");
        assert!(frames <= out.len() / channels, "concealment output is too short");
        &mut out[..frames * channels]
    }

    fn conceal_pcm(&mut self, mut pcm: &mut [f32]) {
        while !pcm.is_empty() {
            let done = self.conceal_piece(pcm);
            pcm = &mut pcm[done * self.channels as usize..];
        }
    }

    /// Conceal a positive multiple of 120 frames per channel without allocating.
    /// Loss follows the last frame's synthesis: SILK, CELT, or both in hybrid.
    /// A redundant CELT tail selects CELT. Before the first packet this writes silence.
    ///
    /// # Panics
    /// Panics if the count is zero, is not a multiple of 120, or exceeds the output capacity.
    pub fn conceal(&mut self, frames: usize, out: &mut [f32]) {
        let pcm = self.loss_output(frames, out);
        self.conceal_pcm(pcm);
    }

    fn save_transition(&mut self, pcm: &mut [f32]) {
        let n = pcm.len().min(FIVE_MS * self.channels as usize);
        self.conceal_piece(&mut pcm[..n]);
        self.transition[..n].copy_from_slice(&pcm[..n]);
    }

    fn decode_frame(
        &mut self, toc: packet::Toc, frame: &[u8], fec: bool, pcm: &mut [f32],
    ) -> Result<(), Error> {
        if frame.len() <= 1 {
            self.conceal_pcm(pcm);
            return Ok(());
        }
        let frames = usize::from(toc.frame);
        let channels = self.channels as usize;
        let stream_channels = 1 + usize::from(toc.stereo);
        let mode = toc.mode;
        let mut dec = RangeDecoder::new(frame);
        let mut transition = match (mode, self.prev_mode) {
            (Mode::Celt, Some(Mode::Silk | Mode::Hybrid)) => !self.prev_redundancy,
            (Mode::Silk | Mode::Hybrid, Some(Mode::Celt)) => true,
            _ => false,
        };
        if transition && mode == Mode::Celt {
            self.save_transition(pcm);
        }

        if mode != Mode::Celt {
            if self.prev_mode == Some(Mode::Celt) {
                self.silk.reset();
            }
            self.control.channels_internal = stream_channels;
            self.control.internal_rate = match toc.bandwidth {
                Bandwidth::Narrow => 8000,
                Bandwidth::Medium => 12000,
                Bandwidth::Wide | Bandwidth::SuperWide | Bandwidth::Full => 16000,
            };
            let lost = if fec { LostFlag::Lbrr } else { LostFlag::Good };
            self.silk_frame(frames, lost, &mut dec)?;
        }

        let mut len = frame.len();
        let mut redundancy = Redundancy::None;
        let mut redundant_rng = 0;
        if !fec && mode != Mode::Celt
            && dec.tell() + 17 + 20 * i32::from(mode == Mode::Hybrid) <= 8 * len as i32
            && (mode == Mode::Silk || dec.bit_logp(12))
        {
            let to_silk = dec.bit_logp(1);
            let tail_bytes = if mode == Mode::Hybrid {
                dec.uint(256) as usize + 2
            } else {
                len - (dec.tell() as usize).div_ceil(8)
            };
            len = len.saturating_sub(tail_bytes);
            if 8 * (len as i32) < dec.tell() {
                // An invalid count discards the tail and makes main CELT conceal.
                len = 0;
            } else {
                dec.shrink_by(tail_bytes);
                redundancy = if to_silk { Redundancy::CeltToSilk } else { Redundancy::SilkToCelt };
                transition = false;
            }
        }
        if transition && mode != Mode::Celt {
            // The previous mode is CELT. Its PLC keeps the preceding end band
            // and does not overwrite the SILK samples just decoded.
            self.save_transition(pcm);
        }

        let end_band = match toc.bandwidth {
            Bandwidth::Narrow => 13,
            Bandwidth::Medium | Bandwidth::Wide => 17,
            Bandwidth::SuperWide => 19,
            Bandwidth::Full => 21,
        };
        let start_band = if mode == Mode::Celt { 0 } else { 17 };
        self.celt.set_stream(0, end_band, stream_channels);
        let transition_pcm = &mut self.transition[..frames.min(FIVE_MS) * channels];
        if redundancy == Redundancy::CeltToSilk {
            // Even a stale CELT->SILK tail contributes its range.
            let _ = self.celt.decode(&frame[len..], 1, transition_pcm);
            redundant_rng = self.celt.final_range();
        }
        self.celt.set_start_band(start_band);
        let result = if mode != Mode::Silk {
            if self.prev_mode.is_some() && self.prev_mode != Some(mode) && !self.prev_redundancy {
                self.celt.reset();
            }
            let lm = (frames / OVERLAP).ilog2() as usize;
            if fec {
                self.celt.conceal(lm, pcm);
                Ok(())
            } else {
                self.celt.decode_with(&mut dec, len, lm, pcm)
            }
        } else {
            pcm.fill(0.0);
            if self.prev_mode == Some(Mode::Hybrid)
                && !(redundancy == Redundancy::CeltToSilk && self.prev_redundancy)
            {
                self.celt.set_start_band(0);
                let _ = self.celt.decode(&[0xff, 0xff], 0, &mut pcm[..OVERLAP * channels]);
            }
            Ok(())
        };
        if mode != Mode::Celt {
            add_silk(&self.silk_pcm, pcm);
        }
        if redundancy == Redundancy::SilkToCelt {
            self.celt.reset();
            self.celt.set_start_band(0);
            let _ = self.celt.decode(&frame[len..], 1, transition_pcm);
            redundant_rng = self.celt.final_range();
            let half = OVERLAP * channels;
            let last = pcm.len() - half;
            smooth_fade(&pcm[last..], &mut transition_pcm[half..], channels);
            pcm[last..].copy_from_slice(&transition_pcm[half..]);
        }
        if transition || (redundancy == Redundancy::CeltToSilk
            && (self.prev_mode != Some(Mode::Silk) || self.prev_redundancy))
        {
            fade_from_transition(transition_pcm, pcm, channels);
        }

        // opus_decoder.c 650-666 keeps range and history before a CELT error
        // returns. The allocator stays within budget (bands.c 1042). If SILK
        // already exhausted it, CELT's silence path brings tell back to 8*len.
        self.range_final = if len <= 1 { 0 } else { dec.rng() ^ redundant_rng };
        self.prev_mode = Some(mode);
        self.prev_redundancy = redundancy == Redundancy::SilkToCelt;
        result
    }

    /// Decode one packet without allocating. Returns frames per output channel,
    /// or `ShortOutput` if the whole packet does not fit.
    /// Frames with at most one payload byte use concealment. An empty packet
    /// (`decode(&[], out)`) returns `BadPacket`. Use [`Self::conceal`] for a missing packet.
    /// On any `Err` the output may have been written and must not be played.
    pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) -> Result<usize, Error> {
        let packet = packet::parse(packet)?;
        let toc = packet.toc;
        let frame_size = usize::from(toc.frame);
        let frames = frame_size * packet.frames().len();
        let channels = self.channels as usize;
        let pcm = out.get_mut(..frames * channels).ok_or(Error::ShortOutput)?;
        // opus_decode_native updates packet state only after parsing and the capacity check.
        self.mode = Some(toc.mode);
        self.frame_size = frame_size;
        for (frame, samples) in packet
            .frames()
            .iter()
            .zip(pcm.chunks_exact_mut(frame_size * channels))
        {
            self.decode_frame(toc, frame, false, samples)?;
        }
        Ok(frames)
    }

    /// Recover the audio immediately before `packet` without allocating.
    /// Writes and returns `frames` samples per channel on success.
    /// Reads the in-band low-rate copy from the packet's first Opus frame only.
    /// Conceals any earlier part of the request and any audio without a copy.
    /// Call [`Self::decode`] on the same packet to play its regular audio next.
    ///
    /// Reading the copy requires at least the packet's frame size (1,920 samples
    /// for 40 ms or 2,880 for 60 ms). A shorter request, a CELT packet, or a
    /// preceding CELT TOC conceals the whole request using the existing stream.
    /// When the first frame is read, the decoder adopts its TOC mode and frame size.
    /// An empty or malformed packet returns `BadPacket`.
    ///
    /// # Panics
    /// Panics if `frames` is zero, is not a multiple of 120, or exceeds the output capacity.
    pub fn decode_fec(
        &mut self, packet: &[u8], frames: usize, out: &mut [f32],
    ) -> Result<usize, Error> {
        let pcm = self.loss_output(frames, out);
        let packet = packet::parse(packet)?;
        let toc = packet.toc;
        let frame_size = usize::from(toc.frame);
        if frames < frame_size || toc.mode == Mode::Celt || self.mode == Some(Mode::Celt) {
            self.conceal_pcm(pcm);
        } else {
            let (leading, copy) = pcm.split_at_mut((frames - frame_size) * self.channels as usize);
            self.conceal_pcm(leading);
            self.mode = Some(toc.mode);
            self.frame_size = frame_size;
            self.decode_frame(toc, packet.frames()[0], true, copy)?;
        }
        Ok(frames)
    }

    /// The last frame's final entropy range, or zero after concealment or reset.
    pub fn final_range(&self) -> u32 {
        self.range_final
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded_packet<const N: usize>(toc: u8, mut seed: u32) -> [u8; N] {
        let mut packet = [0; N];
        packet[0] = toc;
        for byte in &mut packet[1..] {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *byte = (seed >> 24) as u8;
        }
        packet
    }

    // For a single 20 ms SILK frame the first two bits per stream channel
    // are VAD and LBRR. The rest of the payload comes from the seeded stream.
    fn speech_packet<const N: usize>(toc: u8, seed: u32, copy: bool) -> [u8; N] {
        let mut packet = seeded_packet::<N>(toc, seed);
        assert_eq!(packet::toc(toc).frame, 960);
        let header = if copy { 0b1100_0000 } else { 0b1000_0000 };
        if packet::toc(toc).stereo {
            packet[1] = (packet[1] & 0x0f) | header | (header >> 2);
        } else {
            packet[1] = (packet[1] & 0x3f) | header;
        }
        packet
    }

    #[test]
    fn a_normal_decode_reads_past_the_lbrr_data() {
        for toc in [0x48, 0x58, 0x4c] {
            let mut packet = seeded_packet::<513>(toc, 0x3218_a67c);
            // 20 ms: VAD and LBRR present on each channel. 60 ms mono:
            // three VAD flags, LBRR present, and an all-three-frames mask.
            packet[1] = 0xff;
            let stereo = packet::toc(toc).stereo;
            let stream_channels = 1 + usize::from(stereo);
            let frames = usize::from(packet::toc(toc).frame);
            let mut normal = Decoder::new(Channels::Stereo);
            assert_eq!(normal.decode(&packet, &mut [0.0; 2 * 2880]), Ok(frames));

            let mut copy = SilkDecoder::new();
            let mut control = DecControl {
                channels_api: 2, channels_internal: stream_channels, internal_rate: 16000,
                payload_ms: (frames / 48) as u32, prev_pitch_lag: 0,
            };
            let mut dec = RangeDecoder::new(&packet[1..]);
            let mut prior = 0;
            for i in 0..frames / 960 {
                assert_eq!(copy.decode(&mut control, LostFlag::Lbrr, i == 0,
                    &mut dec, &mut [0; 2 * 960]), Ok(960));
                assert!(dec.tell_frac() > prior, "LBRR symbols in frame {i}");
                prior = dec.tell_frac();
            }
            let position = (dec.tell_frac(), dec.rng());
            assert!(position.0 > copy.header_end.0, "the copy contained coded audio");
            assert_eq!(position, normal.silk.header_end, "TOC {toc:#04x}");
            println!("LBRR boundary: {} ms, {stream_channels} stream ch, tell_frac={} rng={}",
                frames / 48, position.0, position.1);
        }
    }

    #[test]
    fn fec_without_a_copy_matches_concealment() {
        for toc in [0x48, 0x4c, 0x78, 0x7c] {
            let warm = speech_packet::<13>(toc, 0xc1ab_1952, false);
            let next = speech_packet::<100>(toc, 0x3eb5_2a78, false);
            for channels in [Channels::Mono, Channels::Stereo] {
                let mut actual = Decoder::new(channels);
                let mut twin = Decoder::new(channels);
                let mut pcm = [0.0; 2 * 960];
                let mut expected = [0.0; 2 * 960];
                for decoder in [&mut actual, &mut twin] {
                    decoder.decode(&warm, &mut pcm).unwrap();
                    assert!(!decoder.prev_redundancy);
                    assert_eq!(decoder.frame_size, 960);
                }
                assert_eq!(actual.decode_fec(&next, 960, &mut pcm), Ok(960));
                twin.conceal(960, &mut expected);
                let samples = 960 * channels as usize;
                assert!(expected[..samples].iter().any(|&x| x != 0.0));
                let first = pcm[..samples].iter().zip(&expected).position(|(a, b)| a != b);
                println!("absent LBRR: TOC={toc:#04x} output={channels:?} samples={samples} first={first:?}");
                assert_eq!(first, None, "TOC {toc:#04x}, {channels:?} output");
                assert_ne!(actual.final_range(), 0);
                assert_eq!(twin.final_range(), 0);
            }
        }
    }

    #[test]
    fn dtx_uses_the_last_synthesis_mode_and_records_the_new_toc() {
        for toc in [0x48, 0x78] {
            let warm = speech_packet::<13>(toc, 0xc1ab_1952, false);
            let mut actual = Decoder::new(Channels::Stereo);
            let mut twin = Decoder::new(Channels::Stereo);
            let mut pcm = [0.0; 2 * 960 + 1];
            let mut expected = [0.0; 2 * 960];
            let synthesis = packet::toc(toc).mode;
            for decoder in [&mut actual, &mut twin] {
                decoder.decode(&warm, &mut pcm).unwrap();
                assert!(!decoder.prev_redundancy);
            }
            // A TOC only, a one-byte payload, then two empty 10 ms frames.
            for (packet, frames) in [(&[0xf8][..], 960), (&[0x48, 0xff], 960), (&[0x61], 960)] {
                pcm.fill(f32::NAN);
                assert_eq!(actual.decode(packet, &mut pcm), Ok(frames));
                let toc = packet::toc(packet[0]);
                for piece in expected[..2 * frames].chunks_exact_mut(2 * usize::from(toc.frame)) {
                    twin.conceal(usize::from(toc.frame), piece);
                }
                assert_eq!(pcm[..2 * frames], expected[..2 * frames]);
                assert!(pcm[2 * frames].is_nan());
                assert_eq!(actual.mode, Some(toc.mode));
                assert_eq!(actual.frame_size, usize::from(toc.frame));
                assert_eq!(actual.prev_mode, Some(synthesis));
                assert_eq!(actual.final_range(), 0);
            }
        }

        // A hybrid frame ending in a redundant CELT tail changes the synthesis
        // used by a subsequent SILK DTX packet.
        let warm = seeded_packet::<513>(0x70, 1211);
        let mut actual = Decoder::new(Channels::Mono);
        let mut twin = Decoder::new(Channels::Mono);
        let mut pcm = [0.0; TEN_MS];
        let mut expected = [0.0; TEN_MS];
        for decoder in [&mut actual, &mut twin] {
            decoder.decode(&warm, &mut pcm).unwrap();
            assert!(decoder.prev_redundancy);
        }
        assert_eq!(actual.decode(&[0x40], &mut pcm), Ok(TEN_MS));
        twin.conceal(TEN_MS, &mut expected);
        assert_eq!(pcm, expected);
        assert_eq!((actual.mode, actual.prev_mode), (Some(Mode::Silk), Some(Mode::Celt)));
        assert_eq!(actual.final_range(), 0);
    }

    #[test]
    fn fec_adds_the_first_frames_silk_copy_to_hybrid_celt_concealment() {
        for (toc, transition) in [(0x48, false), (0x68, false), (0x78, true)] {
            let first = speech_packet::<97>(toc, 0x7b81_62ac, true);
            let second = speech_packet::<97>(toc, 0x134c_b125, false);
            let mut packet = [0; 193];
            packet[..97].copy_from_slice(&first);
            packet[0] |= 1; // Two CBR frames; only the first carries the requested copy.
            packet[97..].copy_from_slice(&second[1..]);
            let mut actual = Decoder::new(Channels::Mono);
            let mut twin = Decoder::new(Channels::Mono);
            let mut pcm = [0.0; 1441];
            for decoder in [&mut actual, &mut twin] {
                if transition {
                    // A SILK DTX TOC after CELT makes FEC eligible, while
                    // prev_mode still needs a CELT->hybrid transition.
                    decoder.decode(&seeded_packet::<97>(0xb8, 17), &mut pcm).unwrap();
                    decoder.decode(&[0x48], &mut pcm).unwrap();
                    assert_eq!(decoder.prev_mode, Some(Mode::Celt));
                } else {
                    decoder.decode(&speech_packet::<13>(toc, 42, false), &mut pcm).unwrap();
                }
            }
            let mut expected = [0.0; 1440];
            let (leading, recovered) = expected.split_at_mut(480);
            twin.conceal(480, leading);
            if transition { twin.silk.reset(); }
            let mut dec = RangeDecoder::new(&first[1..]);
            twin.control.channels_internal = 1;
            twin.control.internal_rate = 16000;
            twin.control.payload_ms = 20;
            let mut silk = [0; 960];
            assert_eq!(twin.silk.decode(&mut twin.control, LostFlag::Lbrr, true,
                &mut dec, &mut silk), Ok(960));
            assert!(dec.tell_frac() > twin.silk.header_end.0, "decoded an LBRR frame");
            let mut prior = [0.0; FIVE_MS];
            if transition {
                twin.celt.set_start_band(0);
                twin.celt.conceal(1, &mut prior);
                twin.celt.reset();
            }
            if toc != 0x48 {
                let end = if toc == 0x68 { 19 } else { 21 };
                twin.celt.set_stream(17, end, 1);
                twin.celt.conceal(3, recovered);
            }
            for (i, sample) in recovered.iter_mut().enumerate() {
                *sample += f32::from(silk[i]) / 32768.0;
                if transition && i < OVERLAP {
                    *sample = prior[i];
                } else if transition && i < FIVE_MS {
                    let w = Mode48::get().window[i - OVERLAP].powi(2);
                    *sample = w * *sample + (1.0 - w) * prior[i];
                }
            }
            pcm.fill(f32::NAN);
            assert_eq!(actual.decode_fec(&packet, 1440, &mut pcm), Ok(1440));
            assert_eq!(pcm[..1440], expected, "TOC {toc:#04x}, transition={transition}");
            assert!(pcm[1440].is_nan());
            assert_eq!(actual.final_range(), dec.rng());
            assert_eq!(actual.mode, Some(packet::toc(toc).mode));
            assert_eq!(actual.frame_size, 960);
        }
    }

    #[test]
    fn fec_checks_the_duration_and_conceals_when_the_copy_cannot_be_read() {
        let warm = speech_packet::<13>(0x48, 42, false);
        let mut pcm = [0.0; 5761];
        let mut expected = [0.0; 960];
        for (toc, prior_celt_toc) in [(0x50, false), (0x80, false), (0x78, true)] {
            let mut actual = Decoder::new(Channels::Mono);
            let mut twin = Decoder::new(Channels::Mono);
            for decoder in [&mut actual, &mut twin] {
                decoder.decode(&warm, &mut pcm).unwrap();
                if prior_celt_toc { decoder.decode(&[0xf8], &mut pcm).unwrap(); }
                assert_eq!(decoder.prev_mode, Some(Mode::Silk));
            }
            let mode = actual.mode;
            twin.conceal(960, &mut expected);
            assert_eq!(actual.decode_fec(&[toc, 0xff, 1], 960, &mut pcm), Ok(960));
            assert_eq!(pcm[..960], expected);
            assert_eq!(actual.final_range(), 0);
            assert_eq!((actual.mode, actual.frame_size), (mode, 960));
        }

        // test_opus_decode.c's fresh PLC, counts and caller errors at 48 kHz.
        let mut decoder = Decoder::new(Channels::Mono);
        for n in [120, 5760] {
            pcm.fill(1.0);
            decoder.conceal(n, &mut pcm);
            assert!(pcm[..n].iter().all(|&x| x == 0.0));
            assert_eq!(pcm[n], 1.0);
        }
        for invalid in [&[][..], &[0x4b], &[0x4b, 0]] {
            assert_eq!(decoder.decode_fec(invalid, 960, &mut pcm), Err(Error::BadPacket));
        }
        assert_eq!(decoder.mode, None);
        for (n, capacity) in [(0, 960), (122, 960), (960, 959)] {
            let bad_call = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                decoder.decode_fec(&warm, n, &mut pcm[..capacity])
            }));
            assert!(bad_call.is_err(), "FEC frames={n}, capacity={capacity}");
            let bad_call = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                decoder.conceal(n, &mut pcm[..capacity])
            }));
            assert!(bad_call.is_err(), "PLC frames={n}, capacity={capacity}");
        }

        // All 256 TOCs, including code 2 VBR and code 3 CBR with two frames.
        for toc in 0..=u8::MAX {
            let mut packet = seeded_packet::<98>(toc, 0xb525_6a17 + u32::from(toc));
            let bytes = match toc & 3 {
                0 | 1 => &packet[..97],
                2 => { packet[1] = 32; &packet[..] }
                _ => { packet[1] = 2; &packet[..] }
            };
            let frames = packet::duration(bytes).unwrap() as usize;
            pcm[frames] = f32::NAN;
            assert_eq!(decoder.decode_fec(bytes, frames, &mut pcm), Ok(frames), "TOC {toc:#04x}");
            assert!(pcm[frames].is_nan());
            decoder.decode(bytes, &mut pcm).unwrap();
        }
        decoder.reset();
        assert_eq!((decoder.mode, decoder.prev_mode), (None, None));
        assert_eq!(decoder.silk.header_end, (0, 0));
    }

    #[test]
    fn the_packet_decodes_after_its_own_fec() {
        for toc in [0x48, 0x4c, 0x78, 0x7c] {
            for copy in [false, true] {
                let packet = speech_packet::<97>(toc, 0x7b81_62ac, copy);
                let mut actual = Decoder::new(Channels::Stereo);
                let mut fresh = Decoder::new(Channels::Stereo);
                let mut pcm = [0.0; 2 * 960];
                assert_eq!(actual.decode_fec(&packet, 960, &mut pcm), Ok(960));
                assert_ne!(actual.final_range(), 0, "a fresh decoder reads the FEC header");
                assert_eq!(actual.decode(&packet, &mut pcm), Ok(960));
                assert_eq!(fresh.decode(&packet, &mut pcm), Ok(960));
                assert_eq!(actual.final_range(), fresh.final_range(), "TOC {toc:#04x}, copy={copy}");
            }
        }
    }

    // These packets all carry one 10 ms, mono, 16 kHz SILK frame.
    // Decode it directly on the twin, leaving its range coder at the tail flag.
    fn twin_silk<'a>(twin: &mut Decoder, packet: &'a [u8], dry: &mut [i16]) -> RangeDecoder<'a> {
        let mut dec = RangeDecoder::new(&packet[1..]);
        twin.control.channels_internal = 1;
        twin.control.internal_rate = 16000;
        twin.control.payload_ms = 10;
        assert_eq!(twin.silk.decode(&mut twin.control, LostFlag::Good, true, &mut dec, dry),
            Ok(TEN_MS));
        dec
    }

    #[test]
    fn an_impossible_hybrid_tail_conceals_only_celt() {
        let warm = seeded_packet::<97>(0x70, 42);
        let packet = seeded_packet::<133>(0x70, 621);
        let mut actual = Decoder::new(Channels::Mono);
        let mut twin = Decoder::new(Channels::Mono);
        let mut pcm = [0.0; TEN_MS];
        for decoder in [&mut actual, &mut twin] {
            decoder.decode(&warm, &mut pcm).unwrap();
            assert!(!decoder.prev_redundancy);
        }
        let mut dry = [0; TEN_MS];
        let mut dec = twin_silk(&mut twin, &packet, &mut dry);
        assert!(dec.bit_logp(12) && dec.bit_logp(1));
        let len = packet.len() - 1 - (dec.uint(256) as usize + 2);
        assert!(8 * len < dec.tell() as usize, "tail overlaps consumed SILK symbols");
        let mut high = [0.0; TEN_MS];
        twin.celt.set_stream(17, 21, 1);
        twin.celt.conceal(2, &mut high);

        assert_eq!(actual.decode(&packet, &mut pcm), Ok(TEN_MS));
        for i in 0..TEN_MS {
            assert_eq!(pcm[i], high[i] + f32::from(dry[i]) / 32768.0, "sample {i}");
        }
        assert_eq!(actual.final_range(), 0);
        assert_eq!(actual.prev_mode, Some(Mode::Hybrid));
        assert!(!actual.prev_redundancy);
    }

    #[test]
    fn a_stale_hybrid_redundant_frame_contributes_only_its_range() {
        let packet = seeded_packet::<513>(0x70, 621);
        let mut actual = Decoder::new(Channels::Mono);
        let mut twin = Decoder::new(Channels::Mono);
        let mut pcm = [0.0; TEN_MS];
        for decoder in [&mut actual, &mut twin] {
            decoder.decode(&[0x40, 0, 0], &mut pcm).unwrap();
            assert_eq!(decoder.prev_mode, Some(Mode::Silk));
            assert!(!decoder.prev_redundancy);
        }
        let mut dry = [0; TEN_MS];
        let mut dec = twin_silk(&mut twin, &packet, &mut dry);
        assert!(dec.bit_logp(12) && dec.bit_logp(1));
        let bytes = dec.uint(256) as usize + 2;
        let len = packet.len() - 1 - bytes;
        dec.shrink_by(bytes);
        twin.celt.set_stream(0, 21, 1);
        twin.celt.decode(&packet[1 + len..], 1, &mut [0.0; FIVE_MS]).unwrap();
        let red_range = twin.celt.final_range();
        twin.celt.reset();
        twin.celt.set_start_band(17);
        let mut high = [0.0; TEN_MS];
        twin.celt.decode_with(&mut dec, len, 2, &mut high).unwrap();

        assert_eq!(actual.decode(&packet, &mut pcm), Ok(TEN_MS));
        assert_eq!(actual.final_range(), dec.rng() ^ red_range);
        for i in 0..TEN_MS {
            assert_eq!(pcm[i], high[i] + f32::from(dry[i]) / 32768.0, "sample {i}");
        }
        assert!(!actual.prev_redundancy);
    }

    #[test]
    fn redundant_frames_on_both_sides_of_hybrid_to_silk_skip_the_silence_frame() {
        let warm = seeded_packet::<513>(0x70, 1211);
        let packet = seeded_packet::<513>(0x40, 621);
        let mut actual = Decoder::new(Channels::Mono);
        let mut twin = Decoder::new(Channels::Mono);
        let mut pcm = [0.0; TEN_MS];
        for decoder in [&mut actual, &mut twin] {
            decoder.decode(&warm, &mut pcm).unwrap();
            assert_eq!(decoder.prev_mode, Some(Mode::Hybrid));
            assert!(decoder.prev_redundancy);
        }
        let mut dry = [0; TEN_MS];
        let mut dec = twin_silk(&mut twin, &packet, &mut dry);
        assert!(dec.tell() + 17 <= 8 * (packet.len() - 1) as i32 && dec.bit_logp(1));
        let tail = &packet[1 + (dec.tell() as usize).div_ceil(8)..];
        let mut red = [0.0; FIVE_MS];
        twin.celt.set_stream(0, 17, 1);
        twin.celt.decode(tail, 1, &mut red).unwrap();

        assert_eq!(actual.decode(&packet, &mut pcm), Ok(TEN_MS));
        assert_eq!(actual.final_range(), dec.rng() ^ twin.celt.final_range());
        for i in 0..TEN_MS {
            let dry = f32::from(dry[i]) / 32768.0;
            let expected = if i < OVERLAP {
                red[i]
            } else if i < FIVE_MS {
                let w = Mode48::get().window[i - OVERLAP].powi(2);
                w * dry + (1.0 - w) * red[i]
            } else {
                dry
            };
            assert_eq!(pcm[i], expected, "sample {i}");
        }
        // The fade replaces the first 2.5 ms completely. Listen to the next
        // CELT overlap too: a spurious silence decode would have advanced it.
        actual.celt.set_start_band(0);
        actual.celt.conceal(1, &mut pcm[..FIVE_MS]);
        twin.celt.conceal(1, &mut red);
        assert_eq!(pcm[..FIVE_MS], red);
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 0x31e9_58b7u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 16
        };
        let mut mono = Decoder::new(Channels::Mono);
        let mut stereo = Decoder::new(Channels::Stereo);
        let mut pcm = [0.0; 2 * 5760];
        let mut packet = [0; 129];
        for i in 0..2048 {
            packet[0] = i as u8;
            let len = (random() % 129) as usize;
            for b in &mut packet[1..1 + len] {
                *b = random() as u8;
            }
            let bytes = &packet[..1 + len];
            for decoder in [&mut mono, &mut stereo] {
                let result = decoder.decode(bytes, &mut pcm);
                if packet::parse(bytes).is_ok() {
                    assert_eq!(result.map(|n| n as u32), packet::duration(bytes),
                        "packet {i}, ch={}, bytes={bytes:02x?}", decoder.channels as usize);
                } else {
                    assert_eq!(result, Err(Error::BadPacket), "packet {i}");
                }
            }
        }
        mono.reset();
        assert_eq!(mono.final_range(), 0);
        assert_eq!(
            mono.decode(&[0x80, 0, 0], &mut pcm[..119]),
            Err(Error::ShortOutput)
        );
        assert_eq!(mono.decode(&[], &mut pcm), Err(Error::BadPacket));
        for (bytes, frames) in [(&[0x80][..], 120), (&[0x80, 0], 120), (&[0], 480), (&[0x60], 480)] {
            pcm.fill(f32::NAN);
            assert_eq!(mono.decode(bytes, &mut pcm), Ok(frames));
            assert!(pcm[..frames].iter().all(|&s| s == 0.0));
            assert!(pcm[frames].is_nan());
            assert_eq!(mono.final_range(), 0);
        }
        // An empty first frame and a real second frame in code 2.
        let old_state = (mono.mode, mono.frame_size);
        let mixed = [0x62, 0, 0, 0];
        assert_eq!(mono.decode(&mixed, &mut pcm[..959]), Err(Error::ShortOutput));
        assert_eq!((mono.mode, mono.frame_size), old_state);
        assert_eq!(mono.prev_mode, None);
        assert_eq!(mono.decode(&mixed, &mut pcm), Ok(960));
        assert_eq!(mono.prev_mode, Some(Mode::Hybrid));
        let mixed = [2, 0, 0, 0];
        assert_eq!(mono.decode(&mixed, &mut pcm[..959]), Err(Error::ShortOutput));
        assert_eq!(mono.decode(&mixed, &mut pcm), Ok(960));
        assert_eq!(mono.prev_mode, Some(Mode::Silk));
    }

    #[test]
    fn conceal_follows_the_last_mode() {
        let mut pcm = [0.0; 960];
        let mut reference = [0.0; 960];
        let mut actual = Decoder::new(Channels::Mono);
        let mut twin = Decoder::new(Channels::Mono);
        let mut seed = 0x5219_1a3bu32;
        let mut packet = [0; 513];
        for byte in &mut packet[1..] {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *byte = (seed >> 24) as u8;
        }

        // 7.5 ms of SILK loss takes the first 360 samples of a 10 ms PLC call.
        packet[0] = 0x48;
        for decoder in [&mut actual, &mut twin] {
            decoder.decode(&packet[..9], &mut pcm).unwrap();
            assert!(!decoder.prev_redundancy);
        }
        actual.conceal(360, &mut pcm);
        twin.control.payload_ms = 10;
        let mut silk_pcm = [0; 480];
        assert_eq!(twin.silk.decode(&mut twin.control, LostFlag::Lost, true,
            &mut RangeDecoder::new(&[]), &mut silk_pcm), Ok(480));
        for (out, sample) in reference.iter_mut().zip(silk_pcm) {
            *out += f32::from(sample) / 32768.0;
        }
        assert_eq!(pcm[..360], reference[..360], "SILK PLC");
        assert_eq!(actual.final_range(), 0);

        // In hybrid a 7.5 ms loss splits into 5 + 2.5 ms. Each piece takes a
        // new SILK PLC frame and adds noise-based CELT PLC above band 17.
        let warm = seeded_packet::<97>(0x70, 42);
        for decoder in [&mut actual, &mut twin] {
            decoder.reset();
            decoder.decode(&warm, &mut pcm).unwrap();
            assert!(!decoder.prev_redundancy);
        }
        actual.conceal(360, &mut pcm);
        for (offset, lm) in [(0, 1), (FIVE_MS, 0)] {
            let len = OVERLAP << lm;
            let high = &mut reference[offset..offset + len];
            twin.celt.set_start_band(17);
            twin.celt.conceal(lm, high);
            assert_eq!(twin.silk.decode(&mut twin.control, LostFlag::Lost, true,
                &mut RangeDecoder::new(&[]), &mut silk_pcm), Ok(TEN_MS));
            for i in 0..len {
                assert_eq!(pcm[offset + i], high[i] + f32::from(silk_pcm[i]) / 32768.0,
                    "hybrid PLC at {}", offset + i);
            }
        }
        assert_eq!(actual.final_range(), 0);

        // Both switches lack a redundant frame. Form the incoming packet on a
        // fresh decoder and crossfade the outgoing mode's 5 ms PLC on the twin.
        let celt = seeded_packet::<73>(0xb0, 73);
        for next in [&celt[..], &warm[..]] {
            let mut incoming = Decoder::new(Channels::Mono);
            incoming.decode(next, &mut reference).unwrap();
            twin.conceal(FIVE_MS, &mut pcm);
            for i in 0..FIVE_MS {
                reference[i] = if i < OVERLAP {
                    pcm[i]
                } else {
                    let w = Mode48::get().window[i - OVERLAP].powi(2);
                    w * reference[i] + (1.0 - w) * pcm[i]
                };
            }
            actual.decode(next, &mut pcm).unwrap();
            assert_eq!(pcm[..TEN_MS], reference[..TEN_MS], "switch to {:?}", packet::toc(next[0]).mode);
            assert_eq!(actual.final_range(), incoming.final_range());
            // Subsequent CELT PLC starts in the just-decoded CELT state.
            twin = incoming;
        }

        // The entropy direction bit chooses which end of a SILK frame contains
        // a fade. These two seeded payloads carry opposite directions.
        for (mut seed, expected_direction) in [(0xa686_bc3bu32, true), (0x1704_5e3b, false)] {
            actual.reset();
            twin.reset();
            for b in &mut packet[1..] {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *b = (seed >> 24) as u8;
            }
            packet[0] = 0xf8;
            for decoder in [&mut actual, &mut twin] {
                decoder.decode(&packet, &mut pcm).unwrap();
            }
            actual.conceal(480, &mut pcm);
            twin.celt.conceal(2, &mut reference[..480]);
            assert_eq!(pcm[..480], reference[..480], "CELT PLC");
            packet[0] = 0x48;
            actual.decode(&packet, &mut pcm).unwrap();

            // Decode the two parts independently. The twin's CELT history
            // contains the preceding packet and the same lost frame.
            let mut dec = RangeDecoder::new(&packet[1..]);
            twin.control.channels_internal = 1;
            twin.control.internal_rate = 16000;
            twin.control.payload_ms = 20;
            let mut dry = [0; 960];
            twin.silk.decode(&mut twin.control, LostFlag::Good, true, &mut dec, &mut dry).unwrap();
            assert!(dec.tell() + 17 <= 8 * (packet.len() - 1) as i32);
            let to_silk = dec.bit_logp(1);
            assert_eq!(to_silk, expected_direction);
            let tail = &packet[1 + (dec.tell() as usize).div_ceil(8)..];
            if !to_silk {
                twin.celt.reset();
            }
            twin.celt.set_stream(0, 17, 1);
            let mut red = [0.0; FIVE_MS];
            twin.celt.decode(tail, 1, &mut red).unwrap();
            assert_eq!(actual.final_range(), dec.rng() ^ twin.celt.final_range());
            for (i, (&out, raw)) in pcm.iter().zip(dry).enumerate() {
                let dry = f32::from(raw) / 32768.0;
                let expected = if to_silk && i < OVERLAP {
                    red[i]
                } else if to_silk && i < FIVE_MS {
                    let w = Mode48::get().window[i - OVERLAP].powi(2);
                    w * dry + (1.0 - w) * red[i]
                } else if !to_silk && i >= 960 - OVERLAP {
                    let j = i - (960 - OVERLAP);
                    let w = Mode48::get().window[j].powi(2);
                    w * red[OVERLAP + j] + (1.0 - w) * dry
                } else {
                    dry
                };
                assert_eq!(out, expected, "redundant fade at {i}, to_silk={to_silk}");
            }
            assert_eq!(actual.prev_redundancy, !to_silk);
            if !to_silk {
                actual.conceal(480, &mut pcm);
                twin.celt.conceal(2, &mut reference[..480]);
                assert_eq!(pcm[..480], reference[..480], "CELT PLC after a redundant tail");
                assert_eq!(actual.prev_mode, Some(Mode::Celt));
                assert!(!actual.prev_redundancy);
                assert_eq!(actual.final_range(), 0);
            }
        }
    }
}
