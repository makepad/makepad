//! The audio codecs a connection sends and takes (RFC 7874 section 3): Opus, and G.711 with the
//! change of sample rate it needs. Everything around them works at 48 kHz.

use makepad_web_types::g711::{alaw, from_alaw, from_ulaw, ulaw};
use makepad_opus::{Bandwidth, Channels, Decoder as OpusDecoder, Encoder as OpusEncoder, EncoderConfig, FrameSize, RATE};

/// Samples of one 20 ms packet at 48 kHz.
pub(crate) const FRAME: usize = FrameSize::Ms20 as usize;
/// The longest packet Opus has, 120 ms.
const LONGEST: usize = 6 * FRAME;
/// 48 kHz to the 8 kHz of G.711.
const RATIO: usize = 6;
const TAPS: usize = 32 * RATIO;
const G711_BPS: u32 = 64_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioCodec { Opus, Pcmu, Pcma }

impl AudioCodec {
    /// The codec `name` at `clock_rate`, as an `a=rtpmap` line gives them.
    pub fn named(name: &str, clock_rate: u32) -> Option<Self> {
        [(Self::Opus, "opus"), (Self::Pcmu, "PCMU"), (Self::Pcma, "PCMA")].into_iter()
            .find(|(codec, n)| name.eq_ignore_ascii_case(n) && clock_rate == codec.clock_rate()).map(|(codec, _)| codec)
    }

    pub fn clock_rate(self) -> u32 { if self == Self::Opus { RATE } else { 8_000 } }

    fn encode(self, sample: i16) -> u8 { if self == Self::Pcma { alaw(sample) } else { ulaw(sample) } }

    fn decode(self, byte: u8) -> i16 { if self == Self::Pcma { from_alaw(byte) } else { from_ulaw(byte) } }
}

/// Goes between 48 and 8 kHz, one way. What 8 kHz cannot carry is filtered off.
struct RateChange {
    taps: Vec<f32>,
    /// The samples the next ones are filtered with.
    heard: Vec<f32>,
}

impl RateChange {
    /// `past`: how many samples before the first new one the filter reads.
    fn new(past: usize) -> Self {
        let cutoff = 3_600.0 / f64::from(RATE);
        let mut taps: Vec<f64> = (0..TAPS).map(|i| {
            let x = i as f64 - (TAPS - 1) as f64 / 2.0;
            let turn = std::f64::consts::TAU * i as f64 / (TAPS - 1) as f64;
            (std::f64::consts::TAU * cutoff * x).sin() / x * (0.54 - 0.46 * turn.cos())
        }).collect();
        let sum: f64 = taps.iter().sum();
        taps.iter_mut().for_each(|t| *t /= sum);
        Self { taps: taps.into_iter().map(|t| t as f32).collect(), heard: vec![0.0; past] }
    }

    fn down() -> Self { Self::new(TAPS - RATIO) }

    fn up() -> Self { Self::new(TAPS / RATIO - 1) }

    /// 48 to 8 kHz. The length of `pcm` is a multiple of six.
    fn lower(&mut self, pcm: &[f32], out: &mut Vec<f32>) {
        self.heard.extend_from_slice(pcm);
        out.extend(self.heard.windows(TAPS).step_by(RATIO).map(|w| w.iter().zip(&self.taps).map(|(s, t)| s * t).sum::<f32>()));
        self.heard.drain(..pcm.len());
    }

    /// 8 to 48 kHz.
    fn raise(&mut self, pcm: &[f32], out: &mut Vec<f32>) {
        self.heard.extend_from_slice(pcm);
        for w in self.heard.windows(TAPS / RATIO) {
            out.extend((0..RATIO).map(|phase| {
                RATIO as f32 * w.iter().rev().zip(self.taps[phase..].iter().step_by(RATIO)).map(|(s, t)| s * t).sum::<f32>()
            }));
        }
        self.heard.drain(..pcm.len());
    }
}

enum EncoderKind {
    Opus(Box<OpusEncoder>),
    G711(RateChange),
}

/// Encodes mono at 48 kHz, 20 ms at a time.
pub(crate) struct AudioEncoder {
    codec: AudioCodec,
    kind: EncoderKind,
    bitrate: u32,
}

impl AudioEncoder {
    pub fn new(codec: AudioCodec, bitrate: u32) -> Self {
        let kind = match codec {
            AudioCodec::Opus => EncoderKind::Opus(Box::new(OpusEncoder::new(EncoderConfig {
                channels: Channels::Mono, bandwidth: Bandwidth::Full, frame: FrameSize::Ms20, bitrate,
            }))),
            AudioCodec::Pcmu | AudioCodec::Pcma => EncoderKind::G711(RateChange::down()),
        };
        Self { codec, kind, bitrate }
    }

    pub fn codec(&self) -> AudioCodec { self.codec }

    /// G.711 has one bitrate.
    pub fn bitrate(&self) -> u32 { if self.codec == AudioCodec::Opus { self.bitrate } else { G711_BPS } }

    pub fn set_bitrate(&mut self, bitrate: u32) {
        self.bitrate = bitrate;
        if let EncoderKind::Opus(opus) = &mut self.kind { opus.set_bitrate(bitrate); }
    }

    /// Writes one packet to `out` and returns its size, 0 when there is nothing to send.
    pub fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> usize {
        match &mut self.kind {
            EncoderKind::Opus(opus) => opus.encode(pcm, out),
            EncoderKind::G711(rate) => {
                let mut low = Vec::with_capacity(pcm.len() / RATIO);
                rate.lower(pcm, &mut low);
                for (byte, s) in out.iter_mut().zip(&low) { *byte = self.codec.encode((s * 32_768.0) as i16); }
                low.len().min(out.len())
            }
        }
    }
}

enum DecoderKind {
    Opus(Box<OpusDecoder>),
    G711(RateChange),
}

/// Decodes packets to 48 kHz. Opus is stereo whatever its sender had, G.711 is mono.
pub(crate) struct AudioDecoder {
    codec: AudioCodec,
    kind: DecoderKind,
    pcm: Vec<f32>,
}

impl AudioDecoder {
    pub fn new(codec: AudioCodec) -> Self {
        let kind = match codec {
            AudioCodec::Opus => DecoderKind::Opus(Box::new(OpusDecoder::new(Channels::Stereo))),
            AudioCodec::Pcmu | AudioCodec::Pcma => DecoderKind::G711(RateChange::up()),
        };
        Self { codec, kind, pcm: Vec::new() }
    }

    pub fn codec(&self) -> AudioCodec { self.codec }

    pub fn channels(&self) -> u8 { if self.codec == AudioCodec::Opus { 2 } else { 1 } }

    /// The samples of one packet, interleaved. `None` for a damaged one.
    pub fn decode(&mut self, packet: &[u8]) -> Option<&[f32]> {
        match &mut self.kind {
            DecoderKind::Opus(opus) => {
                self.pcm.resize(2 * LONGEST, 0.0);
                let frames = opus.decode(packet, &mut self.pcm).ok()?;
                self.pcm.truncate(2 * frames);
            }
            DecoderKind::G711(rate) => {
                let low: Vec<f32> = packet.iter().map(|b| f32::from(self.codec.decode(*b)) / 32_768.0).collect();
                self.pcm.clear();
                rate.raise(&low, &mut self.pcm);
            }
        }
        Some(&self.pcm)
    }

    /// 20 ms in place of a packet that never came. G.711 repeats what it has, fading out.
    pub fn conceal(&mut self) -> &[f32] {
        let last = self.pcm.len();
        match &mut self.kind {
            DecoderKind::Opus(opus) => {
                self.pcm.resize(2 * LONGEST, 0.0);
                opus.conceal(FRAME, &mut self.pcm);
                self.pcm.truncate(2 * FRAME);
            }
            DecoderKind::G711(_) => {
                self.pcm = (0..FRAME).map(|i| if last == 0 { 0.0 } else { self.pcm[i % last] * 0.5 }).collect();
            }
        }
        &self.pcm
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g711_keeps_to_its_tables() {
        // ITU-T G.711, tables 1a to 2b: the largest values, the smallest, and the same ones back.
        assert_eq!([0xff, 0x80, 0x00, 0xf0, 0xe7].map(from_ulaw), [0, 32_124, -32_124, 120, 260]);
        assert_eq!([0xd5, 0x55, 0xaa, 0x2a, 0xc5].map(from_alaw), [8, -8, 32_256, -32_256, 264]);
        for byte in 0..=255u8 {
            assert_eq!(alaw(from_alaw(byte)), byte);
            // Mu-law has two zeros.
            assert_eq!(ulaw(from_ulaw(byte)), if byte == 0x7f { 0xff } else { byte });
        }
        for sample in [i16::MIN, i16::MAX, -1, 0, 1, 127, 128, 255, 256, -256, -257] {
            let near = |back: i16| (i32::from(back) - i32::from(sample)).abs() <= 16 + i32::from(sample).abs() / 25;
            assert!(near(from_ulaw(ulaw(sample))) && near(from_alaw(alaw(sample))), "{sample}");
        }
    }

    #[test]
    fn g711_carries_what_a_telephone_does() {
        let loudness = |pcm: &[f32]| (pcm.iter().map(|s| s * s).sum::<f32>() / pcm.len() as f32).sqrt();
        for codec in [AudioCodec::Pcmu, AudioCodec::Pcma] {
            for (hz, kept) in [(440.0, true), (3_000.0, true), (4_600.0, false), (12_000.0, false)] {
                let (mut encoder, mut decoder) = (AudioEncoder::new(codec, 32_000), AudioDecoder::new(codec));
                let mut heard = Vec::new();
                for frame in 0..5 {
                    let pcm: Vec<f32> = (0..FRAME).map(|i| ((frame * FRAME + i) as f32 * hz * std::f32::consts::TAU / 48_000.0).sin() * 0.5).collect();
                    let mut packet = [0; 200];
                    assert_eq!(encoder.encode(&pcm, &mut packet), 160);
                    heard.extend_from_slice(decoder.decode(&packet[..160]).unwrap());
                }
                assert_eq!(heard.len(), 5 * FRAME);
                let level = loudness(&heard[FRAME..]);
                assert!(if kept { (level - 0.3535).abs() < 0.02 } else { level < 0.02 }, "{codec:?} {hz} Hz: {level}");
                let gap = loudness(decoder.conceal());
                assert!(loudness(decoder.conceal()) < gap || !kept);
            }
        }
    }
}
