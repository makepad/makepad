mod opus_quality;

use makepad_opus::{Channels, Decoder, Encoder, EncoderConfig};
use opus_quality::*;

// These values come from O5's final table. The SHAREOPUS plan records their history.
const NMR: [[f64; 4]; 6] = [
    [-0.542, -3.126, -7.046, -9.189],
    [1.037, -0.496, -3.352, -5.182],
    [-7.873, -10.775, -18.949, -20.435],
    [2.837, 1.411, -1.622, -3.697],
    [-0.960, -3.423, -8.561, -11.253],
    [7.761, 6.693, 2.569, -0.524],
];
const BAND_ERROR: [[f64; 4]; 6] = [
    [23.924, 23.098, 18.180, 17.905],
    [4.309, 4.059, 2.922, 1.806],
    [0.996, 0.512, 0.227, 0.227],
    [6.383, 5.020, 3.182, 1.853],
    [4.438, 2.025, 0.757, 0.443],
    [41.973, 31.984, 31.474, 23.646],
];
const PRE_ECHO: [f64; 4] = [-21.400, -24.024, -20.349, -24.718];
const SPEECH_BAND_ERROR: f64 = 0.557;
const MARGIN: f64 = 2.0;

fn check_bands(name: &str, rate: u32, energy: &[[Option<f64>; BANDS]], limit: f64) {
    for (channel, bands) in energy.iter().enumerate() {
        let expected = if name == "speech" { 15 } else if name == "hard_pan" && channel == 1 { 0 } else { BANDS };
        assert_eq!(bands.iter().flatten().count(), expected, "{name} {rate}, channel {channel} reference bands");
        for (band, ratio) in bands.iter().enumerate() {
            if let Some(db) = ratio {
                assert!(db.abs() <= limit, "{name} {rate} bit/s, band {band}, channel {channel}: {db:.3} dB (bound ±{limit:.3})");
            }
        }
    }
}

fn check_share(name: &str) {
    let i = SIGNALS.iter().position(|&n| n == name).unwrap();
    let pcm = signal(name);
    let mut previous = f64::INFINITY;
    for (r, rate) in RUNGS.into_iter().enumerate() {
        let m = measure(name, share(rate), &pcm);
        let limit = NMR[i][r] + MARGIN;
        assert!(
            m.nmr.mean < previous,
            "{name} {rate} mean NMR {:.3} dB, previous rung {previous:.3}",
            m.nmr.mean
        );
        assert!(
            m.nmr.mean <= limit && m.nmr.worst_second <= limit,
            "{name} {rate} mean/worst NMR {:.3}/{:.3} dB, bound {limit:.3}",
            m.nmr.mean,
            m.nmr.worst_second
        );
        previous = m.nmr.mean;
        check_bands(name, rate, &m.energy_db, BAND_ERROR[i][r] + MARGIN);
        if let Some(clicks) = m.clicks {
            for (click, db) in clicks.iter().enumerate() {
                assert!(
                    *db <= PRE_ECHO[r] + MARGIN,
                    "{name} {rate} click {click}: {db:.3} dB"
                );
            }
        }
        let reference = m.reference_image.unwrap();
        let decoded = m.decoded_image.unwrap();
        for b in 0..BANDS {
            if name == "hard_pan" {
                assert!(
                    decoded[b] >= 30.,
                    "{name} {rate} band {b}: {:.3} dB L/R",
                    decoded[b]
                );
            } else if name == "centred" {
                assert!(
                    (decoded[b] - reference[b]).abs() <= 1.,
                    "{name} {rate} band {b}: {:.3} dB L/R",
                    decoded[b]
                );
            }
        }
    }
}

#[test]
fn noise_stays_under_the_mask() {
    for name in ["music", "dense", "noise_bursts"] {
        check_share(name);
    }
}

#[test]
fn a_click_has_no_pre_echo() {
    check_share("click_train");
}

#[test]
fn the_image_holds() {
    check_share("hard_pan");
    check_share("centred");
}

#[test]
fn speech_holds_its_wideband_spectrum() {
    let pcm = speech();
    let m = measure("speech", voice(), &pcm);
    assert!(
        m.nmr.mean <= -8.716 + MARGIN,
        "speech mean NMR {:.3} dB",
        m.nmr.mean
    );
    assert!(
        m.nmr.worst_second <= -8.607 + MARGIN,
        "speech worst-second NMR {:.3} dB",
        m.nmr.worst_second
    );
    check_bands("speech", voice().bitrate, &m.energy_db, SPEECH_BAND_ERROR + MARGIN);
}

const LOSS_FRAMES: [usize; 4] = [20, 40, 60, 80];

fn speech_packets_and_recovery(
    config: EncoderConfig,
    pcm: &[f32],
    loss_percent: u8,
) -> (Vec<Vec<u8>>, [f64; 4]) {
    let frame_size = config.frame as usize;
    let samples = frame_size * config.channels as usize;
    let toc = if config.channels == Channels::Mono { 0xb8 } else { 0xfc };
    let mut encoder = Encoder::new(config);
    encoder.set_loss_percent(loss_percent);
    let mut decoder = Decoder::new(config.channels);
    let mut packet = [0; 1276];
    let mut clean = vec![0.0; pcm.len()];
    assert_eq!(pcm.len() % samples, 0);
    let mut packets = Vec::with_capacity(pcm.len() / samples);
    for (frame, (input, output)) in pcm.chunks_exact(samples)
        .zip(clean.chunks_exact_mut(samples))
        .enumerate()
    {
        let len = encoder.encode(input, &mut packet);
        assert_eq!(len, encoder.packet_bytes(), "{config:?}, loss {loss_percent}%, frame {frame}");
        assert_eq!(packet[0], toc, "{config:?}, loss {loss_percent}%, frame {frame}");
        let encoded = &packet[..len];
        assert_eq!(decoder.decode(encoded, output), Ok(frame_size),
            "{config:?}, loss {loss_percent}%, frame {frame}");
        assert_eq!(decoder.final_range(), encoder.final_range(),
            "{config:?}, loss {loss_percent}%, frame {frame}");
        packets.push(encoded.to_vec());
    }

    let mut output = vec![0.0; samples];
    let errors = LOSS_FRAMES.map(|lost| {
        let mut decoder = Decoder::new(config.channels);
        for packet in &packets[..lost] {
            assert_eq!(decoder.decode(packet, &mut output), Ok(frame_size));
        }
        decoder.conceal(frame_size, &mut output);
        // Only the five following packets measure recovery. The concealed output is discarded.
        let first = lost + 1;
        let mut error = 0.0;
        let references = clean[first * samples..].chunks_exact(samples);
        for (packet, reference) in packets[first..first + 5].iter().zip(references) {
            assert_eq!(decoder.decode(packet, &mut output), Ok(frame_size));
            for (&got, &expected) in output.iter().zip(reference) {
                let diff = f64::from(got) - f64::from(expected);
                error += diff * diff;
            }
        }
        error
    });
    (packets, errors)
}

#[test]
fn expected_loss_changes_the_stream_not_its_validity() {
    let mono = speech();
    let stereo: Vec<_> = mono.iter().flat_map(|&sample| [sample, sample]).collect();
    let mut totals = Vec::new();
    for config in std::iter::once(voice()).chain(RUNGS.map(share)) {
        let pcm = if config.channels == Channels::Mono { &mono } else { &stereo };
        let (zero_packets, zero_errors) = speech_packets_and_recovery(config, pcm, 0);
        let (ten_packets, ten_errors) = speech_packets_and_recovery(config, pcm, 10);
        let changed = zero_packets.iter().zip(&ten_packets).filter(|(a, b)| a != b).count();
        assert!(changed > 0, "{config:?}: identical packets at 0% and 10% expected loss");

        let zero: f64 = zero_errors.iter().sum();
        let ten: f64 = ten_errors.iter().sum();
        eprintln!(
            "{config:?}: {changed}/{} packets changed; recovery at {LOSS_FRAMES:?}, \
             0% {zero_errors:.12?} total {zero:.12}, 10% {ten_errors:.12?} total {ten:.12}",
            ten_packets.len()
        );
        totals.push((config, zero, ten));
    }
    // Removing pitch gain and favouring intra energies should speed resynchronisation.
    // This is a design expectation for the summed recovery error on this signal.
    // We assert the sum over the four loss positions because a single position may go either way.
    for (config, zero, ten) in totals {
        assert!(ten <= zero, "{config:?}: recovery squared error at 10% {ten} exceeds 0% {zero}");
    }
}
