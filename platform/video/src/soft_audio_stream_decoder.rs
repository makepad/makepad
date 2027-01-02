#![forbid(unsafe_code)]

//! AAC-LC access units to interleaved float PCM where the system has no AAC decoder, as on MakepadOS.

use crate::{CloseRequest, VideoFileError};
use makepad_audio_decode::aac::{AacConfig, AacDecoder};

#[cfg(all(test, any(target_os = "macos", all(target_os = "linux", not(makepad_os)))))]
#[allow(dead_code)]
#[path = "../../../libs/audio_decode/src/aac/tables.rs"]
mod tables;
#[cfg(all(test, any(target_os = "macos", all(target_os = "linux", not(makepad_os)))))]
#[path = "../../../libs/audio_decode/src/aac/units.rs"]
mod units;

pub struct AudioStreamDecoder {
    decoder: AacDecoder,
    started: bool,
    ended: bool,
    close: CloseRequest,
}

impl AudioStreamDecoder {
    pub fn decodes_aac() -> bool {
        true
    }

    /// Whether the stream that an AudioSpecificConfig describes is one this decodes.
    pub fn supports_aac_config(config: &[u8]) -> bool {
        AacConfig::parse(config).is_ok()
    }

    /// The AudioSpecificConfig describes the stream. A container that declares it otherwise is
    /// overruled: its rate and channels may be those of the spectral band replication and parametric
    /// stereo that this decoder leaves out, so [`Self::output_format`] is the one to play by.
    pub fn new_aac(config: &[u8], _sample_rate: u32, _channels: u8, close: CloseRequest) -> Result<Self, VideoFileError> {
        let config = AacConfig::parse(config).map_err(|e| VideoFileError::new(format!("AAC AudioSpecificConfig: {e}")))?;
        Ok(Self { decoder: AacDecoder::new(config), started: false, ended: false, close })
    }

    /// Set once a packet has decoded.
    pub fn output_format(&self) -> Option<(u32, u8)> {
        let config = self.decoder.config();
        self.started.then_some((config.sample_rate(), config.channels()))
    }

    fn check_open(&self) -> Result<(), VideoFileError> {
        if self.close.is_closed() { return Err(VideoFileError::new("AAC decoder closed")); }
        Ok(())
    }

    /// Appends the packet's 1024 frames, or nothing on an error, which leaves the stream playable.
    pub fn push_packet_into(&mut self, frame: &[u8], _pts_100ns: i64, out: &mut Vec<f32>) -> Result<(), VideoFileError> {
        self.check_open()?;
        if self.ended { return Err(VideoFileError::new("AAC packet after end of stream")); }
        if frame.is_empty() { return Ok(()); }
        self.decoder.decode_into(frame, out).map_err(|e| VideoFileError::new(format!("AAC packet: {e}")))?;
        self.started = true;
        Ok(())
    }

    /// Ends the input. Every packet's samples came with its push.
    pub fn flush_into(&mut self, _out: &mut Vec<f32>) -> Result<(), VideoFileError> {
        self.check_open()?;
        self.ended = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_opens_plays_ends_and_closes() {
        assert!(AudioStreamDecoder::decodes_aac());
        for channels in 1..=8 {
            let config = [0x11, 0x80 | channels << 3];
            // Whatever the container says.
            let opens = AudioStreamDecoder::new_aac(&config, 48_000, 2, CloseRequest::default()).is_ok();
            assert_eq!(AudioStreamDecoder::supports_aac_config(&config), opens);
            // Configuration 7 is eight channels.
            assert_eq!(opens, channels <= 2, "{channels} channels");
        }
        assert!(AudioStreamDecoder::new_aac(&[], 48_000, 2, CloseRequest::default()).is_err());
        let close = CloseRequest::default();
        // The container gives the doubled rate and the two channels of an HE-AAC v2 stream.
        let mut decoder = AudioStreamDecoder::new_aac(&[0x13, 0x08], 48_000, 2, close.clone()).unwrap();
        let mut out = vec![1.0];
        assert!(decoder.push_packet_into(&[0x01], 0, &mut out).is_err());
        assert_eq!((decoder.output_format(), &out[..]), (None, &[1.0][..]));
        // One silent channel, and the end.
        decoder.push_packet_into(&[0x01, 0x20, 0, 0x07], 0, &mut out).unwrap();
        assert_eq!((decoder.output_format(), out.len()), (Some((24_000, 1)), 1025));
        decoder.flush_into(&mut out).unwrap();
        assert!(decoder.push_packet_into(&[0x01, 0x20, 0, 0x07], 0, &mut out).is_err());
        close.close();
        assert!(decoder.flush_into(&mut out).is_err());
        assert_eq!(out.len(), 1025);
    }

    /// The decoder against the system's own, over random streams that use every tool.
    #[cfg(any(target_os = "macos", all(target_os = "linux", not(makepad_os))))]
    mod against_the_system {
        use super::*;
        use crate::audio_stream_decoder::AAC_RATES;
        use crate::AudioStreamDecoder as SystemDecoder;
        use crate::soft_audio_stream_decoder::units::Units;

        /// The PCM of both decoders, ours first.
        fn decode(units: &[Vec<u8>], rate_index: usize, channels: usize) -> [Vec<f32>; 2] {
            let asc = [0x10 | (rate_index >> 1) as u8, (rate_index << 7) as u8 | (channels << 3) as u8];
            let (rate, count) = (AAC_RATES[rate_index], channels as u8);
            let mut ours = AudioStreamDecoder::new_aac(&asc, rate, count, CloseRequest::default()).unwrap();
            let mut system = SystemDecoder::new_aac(&asc, rate, count, CloseRequest::default()).unwrap();
            let mut pcm = [Vec::new(), Vec::new()];
            for (i, unit) in units.iter().enumerate() {
                let pts = i as i64 * 1024 * 10_000_000 / i64::from(rate);
                ours.push_packet_into(unit, pts, &mut pcm[0]).unwrap();
                system.push_packet_into(unit, pts, &mut pcm[1]).unwrap();
            }
            ours.flush_into(&mut pcm[0]).unwrap();
            system.flush_into(&mut pcm[1]).unwrap();
            assert_eq!(ours.output_format(), system.output_format());
            assert_eq!(pcm[0].len(), pcm[1].len());
            pcm
        }

        fn energy(pcm: impl Iterator<Item = f32>) -> f64 {
            pcm.map(|s| f64::from(s).powi(2)).sum()
        }

        #[test]
        fn every_tool_gives_the_same_samples() {
            if !SystemDecoder::decodes_aac() { return; }
            let mut worst = f64::INFINITY;
            // The systems leave out the last rate, 7350 Hz.
            for rate_index in 0..12 {
                for channels in 1..=2 {
                    for seed in 0..4 {
                        let mut units = Units::new((seed * 100 + rate_index * 2 + channels) as u64, rate_index, channels);
                        // GStreamer's decoder takes a mark on all bands for one on each intensity band,
                        // and turns their phase around. The standard and Apple's do not.
                        units.all_marked = cfg!(target_os = "macos");
                        let units: Vec<_> = (0..12).map(|_| units.unit()).collect();
                        let [ours, system] = decode(&units, rate_index, channels);
                        let signal = energy(system.iter().copied());
                        let error = energy(ours.iter().zip(&system).map(|(a, b)| a - b));
                        assert!(signal > 1e-3);
                        let snr = 10.0 * (signal / error.max(1e-30)).log10();
                        assert!(snr > 90.0, "{} Hz, {channels} channels, seed {seed}: {snr:.1} dB", AAC_RATES[rate_index]);
                        worst = worst.min(snr);
                    }
                }
            }
            println!("AAC-LC against the system decoder: at least {worst:.1} dB");
        }

        /// Units that an encoder made: the recorded stereo tone, over and over so that it overlaps with
        /// itself, and a mono and a stereo stream from the system's encoder.
        #[cfg(target_os = "macos")]
        #[test]
        fn recorded_and_encoded_streams_give_the_same_samples() {
            use crate::apple_audio_stream_decoder::tests::{encode, TONE};
            use makepad_apple_sys::AudioFormatId;
            assert!(SystemDecoder::decodes_aac());
            for (name, units, channels) in [
                ("recorded", vec![TONE.to_vec(); 8], 2),
                ("mono", encode(AudioFormatId::MPEG4AAC, 48_000, 1), 1),
                ("stereo", encode(AudioFormatId::MPEG4AAC, 48_000, 2), 2),
            ] {
                let [ours, system] = decode(&units, 3, channels);
                assert_eq!(ours.len(), units.len() * 1024 * channels);
                assert!(system.iter().any(|s| s.abs() > 0.1), "{name}: a tone");
                let error = energy(ours.iter().zip(&system).map(|(a, b)| a - b));
                let snr = 10.0 * (energy(system.iter().copied()) / error.max(1e-30)).log10();
                println!("AAC-LC {name}, {} units against the system decoder: {snr:.1} dB", units.len());
                assert!(snr > 90.0, "{name}: {snr:.1} dB");
            }
        }

        /// The noise of two decoders differs, but not its level. Apple's leaves out that marked bands
        /// share their noise, so the crate's own tests check that.
        #[test]
        fn substituted_noise_has_the_same_level() {
            if !SystemDecoder::decodes_aac() { return; }
            let mut units = Units::new(5, 3, 2);
            units.noise = true;
            let units: Vec<_> = (0..60).map(|_| units.unit()).collect();
            let [ours, system] = decode(&units, 3, 2).map(|pcm| energy(pcm.into_iter()));
            println!("AAC noise: energy {ours}, the system's {system}");
            assert!(system > 0.0 && (ours / system - 1.0).abs() < 0.05);
        }
    }
}
