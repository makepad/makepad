#[path = "../../audio_encode/tests/common/mod.rs"]
mod common;

use makepad_opus::{
    Bandwidth, Channels, Decoder, Encoder, EncoderConfig, FrameSize, LOOKAHEAD, MAX_FRAME, RATE,
};
use std::f64::consts::TAU;

const RUNGS: [u32; 4] = [48_000, 64_000, 96_000, 128_000];

fn stereo(bitrate: u32) -> EncoderConfig {
    EncoderConfig {
        channels: Channels::Stereo,
        bandwidth: Bandwidth::Full,
        frame: FrameSize::Ms20,
        bitrate,
    }
}

fn voice() -> EncoderConfig {
    EncoderConfig {
        channels: Channels::Mono,
        bandwidth: Bandwidth::Wide,
        frame: FrameSize::Ms20,
        bitrate: 32_000,
    }
}

fn toc(config: EncoderConfig) -> u8 {
    match (config.channels, config.frame) {
        (Channels::Stereo, FrameSize::Ms20) => 0xfc,
        (Channels::Stereo, FrameSize::Ms10) => 0xf4,
        (Channels::Mono, FrameSize::Ms20) => 0xb8,
        _ => unreachable!(),
    }
}

fn round_trip(config: EncoderConfig, pcm: &[f32], bytes: usize) -> Vec<f32> {
    let frame_samples = config.frame as usize * config.channels as usize;
    assert_eq!(pcm.len() % frame_samples, 0);
    let mut encoder = Encoder::new(config);
    let mut decoder = Decoder::new(config.channels);
    let mut packet = [0; 1276];
    let mut decoded = vec![0.0; pcm.len()];
    assert_eq!(encoder.packet_bytes(), bytes);
    for (i, (input, output)) in pcm
        .chunks_exact(frame_samples)
        .zip(decoded.chunks_exact_mut(frame_samples))
        .enumerate()
    {
        let count = encoder.encode(input, &mut packet);
        assert_eq!(count, bytes, "{config:?}, frame {i}");
        assert_eq!(packet[0], toc(config), "{config:?}, frame {i}");
        assert_eq!(
            decoder.decode(&packet[..count], output),
            Ok(config.frame as usize),
            "{config:?}, frame {i}"
        );
        assert_eq!(
            encoder.final_range(),
            decoder.final_range(),
            "{config:?}, frame {i}"
        );
    }
    decoded
}

#[test]
fn every_packet_decodes_with_the_same_final_range() {
    let music = common::music(RATE, 2, 1.0);
    for (rate, bytes) in RUNGS.into_iter().zip([120, 160, 240, 320]) {
        round_trip(stereo(rate), &music, bytes);
    }
    round_trip(
        EncoderConfig {
            frame: FrameSize::Ms10,
            ..stereo(64_000)
        },
        &music,
        80,
    );
    round_trip(voice(), &common::music(RATE, 1, 1.0), 80);
}

#[test]
fn a_starved_rate_sends_the_references_plc_request() {
    let mut encoder = Encoder::new(voice());
    let mut out = [0xff; 80];
    for (rate, expected) in [(500, &[0x78][..]), (800, &[0x7b, 1][..])] {
        encoder.set_bitrate(rate);
        assert_eq!(encoder.packet_bytes(), expected.len());
        let bytes = encoder.encode(&[0.0; MAX_FRAME], &mut out);
        assert_eq!(&out[..bytes], expected);
        assert_eq!(encoder.final_range(), 0);
    }
    encoder.set_bitrate(32_000);
    encoder.encode(&[0.0; MAX_FRAME], &mut out);
    encoder.set_bitrate(1);
    assert_eq!(encoder.encode(&[0.0; MAX_FRAME], &mut out), 1);
    assert_eq!(out[0], 0xb8, "starvation retains the last CELT TOC");
    encoder.reset();
    assert_eq!(encoder.encode(&[0.0; MAX_FRAME], &mut out), 1);
    assert_eq!(out[0], 0x78, "reset restores the initial hybrid TOC");
}

#[test]
fn a_short_output_makes_a_smaller_valid_packet() {
    let config = stereo(64_000);
    let music = common::music(RATE, 2, 0.02);
    let mut encoder = Encoder::new(config);
    let mut decoder = Decoder::new(config.channels);
    let mut output = [0.0; 2 * MAX_FRAME];
    let mut packet = [0xf7; 161];
    // Also cross both channel thresholds, the first non-starved size and the
    // stereo-width fade on the return to full rate without resetting state.
    for (bytes, expected_toc) in [
        (40, 0xf8),
        (3, 0xf8),
        (48, 0xf8),
        (52, 0xfc),
        (48, 0xfc),
        (160, 0xfc),
    ] {
        packet.fill(0xf7);
        assert_eq!(encoder.encode(&music, &mut packet[..bytes]), bytes);
        assert_eq!(packet[bytes], 0xf7);
        assert_eq!(packet[0], expected_toc, "budget {bytes}");
        assert_eq!(decoder.decode(&packet[..bytes], &mut output), Ok(MAX_FRAME));
        assert_eq!(
            encoder.final_range(),
            decoder.final_range(),
            "budget {bytes}"
        );
    }
    assert_eq!(encoder.packet_bytes(), 160);
}

#[test]
fn the_largest_packet_is_1276_bytes() {
    let config = stereo(u32::MAX);
    let mut enc = Encoder::new(config);
    let mut dec = Decoder::new(config.channels);
    let mut packet = [0xf7; 1280];
    let mut decoded = [0.0; 2 * MAX_FRAME];
    let pcm = common::music(RATE, 2, 0.02);
    assert_eq!(enc.packet_bytes(), 1276);
    let bytes = enc.encode(&pcm, &mut packet);
    assert_eq!(bytes, 1276);
    assert_eq!(packet[bytes..], [0xf7; 4]);
    assert_eq!(dec.decode(&packet[..bytes], &mut decoded), Ok(MAX_FRAME));
    assert_eq!(dec.final_range(), enc.final_range());
}

#[test]
fn a_reset_encoder_is_a_new_one() {
    let config = stereo(64_000);
    let mut enc = Encoder::new(config);
    let mut pcm = common::music(RATE, 2, 0.08);
    for frame in pcm.chunks_exact_mut(2 * MAX_FRAME) {
        for sample in frame.iter_mut() {
            *sample *= 0.01;
        }
        frame[2 * 320] += 0.8;
        frame[2 * 640 + 1] -= 0.7;
    }
    let mut packet = [0; 160];
    for frame in pcm.chunks_exact(2 * MAX_FRAME) {
        enc.encode(frame, &mut packet);
    }
    enc.reset();
    let mut new = Encoder::new(config);
    let mut expected = [0xfe; 160];
    for frame in pcm.chunks_exact(2 * MAX_FRAME) {
        assert_eq!(
            enc.encode(frame, &mut packet),
            new.encode(frame, &mut expected)
        );
        assert_eq!(packet, expected);
        assert_eq!(enc.final_range(), new.final_range());
    }
}

// Coherent sine/cosine projection, so gain and crosstalk are phase independent.
fn amplitude(pcm: &[f32], channels: usize, channel: usize, hz: f64) -> f64 {
    let mut real = 0.0;
    let mut imag = 0.0;
    for (i, &x) in pcm[channel..].iter().step_by(channels).enumerate() {
        let (s, c) = (TAU * hz * i as f64 / f64::from(RATE)).sin_cos();
        real += f64::from(x) * c;
        imag += f64::from(x) * s;
    }
    2.0 * real.hypot(imag) / (pcm.len() / channels) as f64
}

#[test]
fn a_voice_packet_is_80_bytes_of_wide_band_celt() {
    const HZ: [f64; 6] = [300.0, 600.0, 1000.0, 1600.0, 2200.0, 3000.0];
    let pcm: Vec<_> = (0..12 * MAX_FRAME)
        .map(|i| {
            let t = i as f64 / f64::from(RATE);
            (0.08 * HZ.iter().map(|hz| (TAU * hz * t).sin()).sum::<f64>()) as f32
        })
        .collect();
    let output = round_trip(voice(), &pcm, 80);
    // Ten complete 20 ms frames contain an integer number of each test tone.
    let measured = &output[MAX_FRAME..11 * MAX_FRAME];
    let gains = HZ.map(|hz| 20.0 * (amplitude(measured, 1, 0, hz) / 0.08).log10());
    eprintln!("300..3000 Hz tone levels (dB): {gains:.2?}");
    for (hz, gain) in HZ.into_iter().zip(gains) {
        assert!(gain.abs() <= 3.0, "{hz} Hz level {gain:.2} dB");
    }
}

#[test]
fn a_stereo_tone_round_trips_at_every_rung() {
    let mut pcm = Vec::new();
    for i in 0..12 * MAX_FRAME {
        for hz in [440.0, 660.0] {
            pcm.push((0.4 * (TAU * hz * i as f64 / f64::from(RATE)).sin()) as f32);
        }
    }
    for (rate, bytes) in RUNGS.into_iter().zip([120, 160, 240, 320]) {
        let decoded = round_trip(stereo(rate), &pcm, bytes);
        let measured = &decoded[2 * MAX_FRAME..22 * MAX_FRAME];
        for (ch, hz) in [440.0, 660.0].into_iter().enumerate() {
            let own = amplitude(measured, 2, ch, hz);
            let other = amplitude(measured, 2, 1 - ch, hz);
            let gain = 20.0 * (own / 0.4).log10();
            let leak = 20.0 * (other / own).log10();
            assert!(gain.abs() <= 1.0, "{rate}, {hz} Hz level {gain:.2} dB");
            assert!(leak <= -30.0, "{rate}, {hz} Hz crosstalk {leak:.2} dB");
        }
    }
}

#[test]
fn the_delay_is_the_lookahead() {
    let mut pcm = vec![0.0; 2 * 6 * MAX_FRAME];
    pcm[2 * 4000..2 * 4001].fill(0.8);
    let decoded = round_trip(stereo(128_000), &pcm, 320);
    for ch in 0..2 {
        let peak = decoded[ch..]
            .iter()
            .step_by(2)
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .unwrap()
            .0;
        assert!(peak.abs_diff(4120) <= 2, "channel {ch} peak at {peak}");
    }
}

#[test]
fn more_bits_are_closer() {
    let pcm = common::music(RATE, 2, 1.0);
    let mut snrs = [0.0; 4];
    for ((rate, bytes), snr) in RUNGS.into_iter().zip([120, 160, 240, 320]).zip(&mut snrs) {
        let output = round_trip(stereo(rate), &pcm, bytes);
        let delay = 2 * LOOKAHEAD;
        *snr = common::snr_db(&pcm[..pcm.len() - delay], &output[delay..]);
    }
    eprintln!("music SNR at 48/64/96/128 kbit/s (dB): {snrs:.2?}");
    assert!(snrs[3] > snrs[0], "48k and 128k SNRs: {snrs:?}");
}

const TONE_AMPLITUDE: f64 = 0.4;
const TONE_HZ: f64 = 440.0;

fn tone_packet(enc: &mut Encoder, channels: usize, frame: usize, packet: &mut [u8]) -> usize {
    let mut input = [0.0; 2 * MAX_FRAME];
    let pcm = &mut input[..channels * MAX_FRAME];
    for (i, sample) in pcm.chunks_exact_mut(channels).enumerate() {
        let phase = TAU * TONE_HZ * (frame * MAX_FRAME + i) as f64 / f64::from(RATE);
        sample.fill((TONE_AMPLITUDE * phase.sin()) as f32);
    }
    enc.encode(pcm, packet)
}

fn rms(pcm: &[f32]) -> f64 {
    (pcm.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / pcm.len() as f64).sqrt()
}

struct ToneLoss {
    channels: Channels,
    steps: [f64; 2],
    rms_ratio: f64,
    recovery_snr: f64,
    burst_rms: [f64; 10],
}

fn measure_tone_loss(config: EncoderConfig) -> ToneLoss {
    let mut encoder = Encoder::new(config);
    let channels = config.channels as usize;
    let mut uninterrupted = Decoder::new(config.channels);
    let mut lost = Decoder::new(config.channels);
    let mut packet = [0; 160];
    let mut reference = vec![0.0; channels * MAX_FRAME];
    let mut output = vec![0.0; channels * MAX_FRAME];
    let mut previous = [0.0; 2];
    let mut rms24 = 0.0;
    let mut rms_ratio = 0.0;
    let mut steps = [0.0_f64; 2];
    let mut recovery_snr = 0.0;
    for frame in 1..=50 {
        let bytes = tone_packet(&mut encoder, channels, frame - 1, &mut packet);
        assert_eq!(uninterrupted.decode(&packet[..bytes], &mut reference), Ok(MAX_FRAME));
        if frame == 25 {
            lost.conceal(MAX_FRAME, &mut output);
            assert_eq!(lost.final_range(), 0);
            rms_ratio = rms(&output) / rms24;
        } else {
            assert_eq!(lost.decode(&packet[..bytes], &mut output), Ok(MAX_FRAME));
        }
        if frame == 24 {
            rms24 = rms(&output);
        }
        if frame == 25 || frame == 26 {
            // Include the jump from the preceding frame, separately for each channel.
            for sample in output.chunks_exact(channels) {
                for c in 0..channels {
                    let delta = (f64::from(sample[c]) - f64::from(previous[c])).abs();
                    steps[frame - 25] = steps[frame - 25].max(delta);
                    previous[c] = sample[c];
                }
            }
        } else {
            previous[..channels].copy_from_slice(&output[output.len() - channels..]);
        }
        if frame == 28 {
            recovery_snr = common::snr_db(&reference, &output);
        }
    }
    // Begin the burst with a full second of uninterrupted tone history.
    let burst_rms = std::array::from_fn(|_| {
        uninterrupted.conceal(MAX_FRAME, &mut output);
        rms(&output)
    });
    eprintln!("{:?}: frame 25/26 peak steps {steps:.8?}, RMS 25/24 {rms_ratio:.8}, recovery SNR {recovery_snr:.4} dB, ten RMS {burst_rms:.8?}", config.channels);
    ToneLoss { channels: config.channels, steps, rms_ratio, recovery_snr, burst_rms }
}

// These three checks share both encoded streams and the same lost-frame history.
fn tone_losses() -> &'static [ToneLoss; 2] {
    static MEASURED: std::sync::OnceLock<[ToneLoss; 2]> = std::sync::OnceLock::new();
    MEASURED.get_or_init(|| [voice(), stereo(64_000)].map(measure_tone_loss))
}

#[test]
fn a_lost_frame_is_concealed_without_a_click() {
    let tone_step = 2.0 * TONE_AMPLITUDE * (0.5 * TAU * TONE_HZ / f64::from(RATE)).sin();
    for loss in tone_losses() {
        let peak = loss.steps[0].max(loss.steps[1]);
        assert!(peak <= 2.0 * tone_step, "{:?} step {peak}, tone step {tone_step}", loss.channels);
        let db = 20.0 * loss.rms_ratio.log10();
        assert!(db.abs() <= 6.0, "{:?} RMS change {db} dB", loss.channels);
    }
}

#[test]
fn a_long_loss_follows_the_reference() {
    for loss in tone_losses() {
        let levels = loss.burst_rms;
        let channels = loss.channels;
        assert!(levels.iter().all(|&v| v <= levels[0]), "{channels:?} burst RMS {levels:?}");
        for pair in levels[..5].windows(2) {
            assert!(pair[1] <= pair[0], "{channels:?} pitch decay {levels:?}");
        }
        let fifth_ratio = levels[4] / levels[0];
        assert!((0.25..=0.6).contains(&fifth_ratio), "{channels:?} RMS 5/1 {fifth_ratio}");
        // Measured drops in dB for frames 6→7 through 9→10:
        // mono 0.117, 4.768, 2.158, 3.136 (6→10: 10.179 dB);
        // stereo 1.388, 3.771, 3.099, 1.863 (6→10: 10.121 dB).
        for pair in levels[5..].windows(2) {
            let rise = 20.0 * (pair[1] / pair[0]).log10();
            assert!(rise <= 1.0, "{channels:?} noise RMS rose {rise} dB, RMS {levels:?}");
        }
        let noise_drop = 20.0 * (levels[5] / levels[9]).log10();
        assert!((7.0..=13.0).contains(&noise_drop), "{channels:?} frame 6 to 10 drop {noise_drop} dB");
        let total = 20.0 * (levels[0] / levels[9]).log10();
        assert!(total >= 12.0, "{channels:?} ten-frame drop {total} dB");
    }
}

#[test]
fn decoding_recovers_after_a_loss() {
    for loss in tone_losses() {
        assert!(loss.recovery_snr >= 20.0, "{:?} frame 28 SNR {} dB", loss.channels, loss.recovery_snr);
    }
}

#[test]
fn concealing_before_any_packet_is_silence() {
    let mut decoder = Decoder::new(Channels::Stereo);
    let mut pcm = [f32::NAN; 2 * MAX_FRAME + 1];
    let mut packet = [0; 160];
    let bytes = tone_packet(&mut Encoder::new(stereo(64_000)), 2, 0, &mut packet);
    for _ in 0..2 {
        pcm.fill(f32::NAN);
        decoder.conceal(840, &mut pcm);
        assert!(pcm[..1680].iter().all(|&v| v == 0.0));
        assert!(pcm[1680..].iter().all(|v| v.is_nan()));
        assert_eq!(decoder.final_range(), 0);
        assert_eq!(decoder.decode(&[0x78], &mut pcm), Ok(MAX_FRAME));
        assert!(pcm[..2 * MAX_FRAME].iter().all(|&v| v == 0.0));
        assert_eq!(decoder.decode(&packet[..bytes], &mut pcm), Ok(MAX_FRAME));
        assert_ne!(decoder.final_range(), 0);
        decoder.reset();
        assert_eq!(decoder.final_range(), 0);
    }
}

#[test]
fn an_empty_frame_is_concealed() {
    let mut enc = Encoder::new(voice());
    let mut first = [0; 80];
    let mut second = [0; 80];
    let mut third = [0; 80];
    tone_packet(&mut enc, 1, 0, &mut first);
    tone_packet(&mut enc, 1, 1, &mut second);
    tone_packet(&mut enc, 1, 2, &mut third);
    // A mono wide-band stream into two output channels. Changing the TOC's
    // bandwidth or stream channels on loss must preserve both noise spectra.
    let mut actual = Decoder::new(Channels::Stereo);
    let mut expected = Decoder::new(Channels::Stereo);
    let mut pcm = [0.0; 2 * 2880];
    let mut reference = [0.0; 2 * 2880];
    for &(empty, frames) in &[
        (&[0x84][..], 120), (&[0xb8, 0xff], 960), (&[0x00], 480),
        (&[0x7c], 960), (&[0x18], 2880),
    ] {
        for dec in [&mut actual, &mut expected] {
            dec.reset();
            assert_eq!(dec.decode(&first, &mut pcm), Ok(MAX_FRAME));
            assert_eq!(dec.decode(&second, &mut pcm), Ok(MAX_FRAME));
        }
        let len = 2 * frames;
        assert_eq!(actual.decode(empty, &mut pcm), Ok(frames));
        for piece in reference[..len].chunks_mut(2 * MAX_FRAME) {
            expected.conceal(piece.len() / 2, piece);
        }
        assert_eq!(pcm[..len], reference[..len], "empty {empty:?}");
        assert_eq!(actual.final_range(), 0);

        // Drive both decoders past the pitch/noise transition. Independently
        // cut 37.5 ms at the new TOC's size, including its 2.5 ms remainder.
        for _ in 0..4 {
            actual.conceal(1800, &mut pcm);
            let mut rest = &mut reference[..3600];
            while !rest.is_empty() {
                let n = [960, 480, 240, 120].into_iter()
                    .find(|&n| n <= frames && 2 * n <= rest.len()).unwrap();
                let (piece, tail) = rest.split_at_mut(2 * n);
                expected.conceal(n, piece);
                rest = tail;
            }
            assert_eq!(pcm[..3600], reference[..3600], "loss following {empty:?}");
        }
    }

    // The packet's final range belongs to its last frame in either order.
    for empty_first in [true, false] {
        for dec in [&mut actual, &mut expected] {
            dec.reset();
            dec.decode(&first, &mut pcm).unwrap();
            dec.decode(&second, &mut pcm).unwrap();
        }
        let data = &third[1..];
        let mut mixed = vec![third[0] | 2, if empty_first { 0 } else { data.len() as u8 }];
        mixed.extend_from_slice(data);
        let (a, b) = reference[..4 * MAX_FRAME].split_at_mut(2 * MAX_FRAME);
        if empty_first {
            expected.conceal(MAX_FRAME, a);
            expected.decode(&third, b).unwrap();
        } else {
            expected.decode(&third, a).unwrap();
            expected.conceal(MAX_FRAME, b);
        }
        assert_eq!(actual.decode(&mixed, &mut pcm), Ok(2 * MAX_FRAME));
        assert_eq!(actual.final_range(), expected.final_range());
        assert_eq!(actual.final_range(), if empty_first { enc.final_range() } else { 0 });
        assert_eq!(pcm[..4 * MAX_FRAME], reference[..4 * MAX_FRAME]);
    }
}
