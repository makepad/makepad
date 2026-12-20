#![forbid(unsafe_code)]

use makepad_video::{AacStreamEncoder, AudioStreamDecoder, CloseRequest};

#[test]
fn malformed_aac_configurations_are_refused() {
    for (rate, channels, bitrate) in [(0, 1, 96000), (48001, 2, 96000), (48000, 0, 96000), (48000, 2, 0)] {
        assert!(AacStreamEncoder::new(rate, channels, bitrate).is_err());
    }
}

#[test]
fn stereo_lc_packets_round_trip_across_irregular_pcm_boundaries() {
    let mut encoder = match AacStreamEncoder::new(48000, 2, 128000) {
        Ok(encoder) => encoder,
        Err(e) if cfg!(all(target_os = "linux", not(makepad_os))) => {
            assert!(e.context.contains("unavailable") || e.context.contains("no GStreamer AAC encoder"), "{e}");
            return;
        }
        Err(e) if cfg!(not(all(any(target_os = "macos", target_os = "linux"), not(makepad_os)))) => {
            assert!(e.context.contains("unavailable"), "{e}");
            return;
        }
        Err(e) => panic!("AAC encoder: {e}"),
    };
    let config = encoder.audio_specific_config();
    assert_eq!(config, [0x11, 0x90]);
    assert!(encoder.push(&[0.0]).is_err());
    assert!(encoder.push(&[0.0, f32::NAN]).is_err());
    let pcm: Vec<_> = (0..12000).flat_map(|i| {
        let phase = i as f32 * std::f32::consts::TAU / 48000.;
        [0.5 * (phase * 440.).sin(), 0.4 * (phase * 880.).sin()]
    }).collect();
    let mut packets = Vec::new();
    for part in pcm.chunks(2 * 317) { packets.extend(encoder.push(part).unwrap()); }
    packets.extend(encoder.flush().unwrap());
    assert!(encoder.flush().unwrap().is_empty());
    assert!(encoder.push(&[0.0, 0.0]).is_err());
    assert!(packets.len() >= 12, "only {} raw packets for 12000 samples", packets.len());
    assert!(packets.iter().all(|p| p.len() >= 3 && !(p[0] == 0xff && p[1] & 0xf6 == 0xf0)));
    if !AudioStreamDecoder::decodes_aac() { return; }
    let mut decoder = AudioStreamDecoder::new_aac(&config, 48000, 2, CloseRequest::default()).unwrap();
    let mut out = Vec::new();
    for (i, packet) in packets.iter().enumerate() {
        decoder.push_packet_into(packet, i as i64 * 1024 * 10_000_000 / 48000, &mut out).unwrap();
    }
    decoder.flush_into(&mut out).unwrap();
    assert_eq!(decoder.output_format(), Some((48000, 2)));
    assert!(out.len() >= pcm.len());
    // Measure both quadratures so the codec's priming delay does not affect the test.
    let gain = |channel: usize, hz: f32| {
        let mut re = 0.;
        let mut im = 0.;
        for (i, frame) in out.chunks_exact(2).enumerate() {
            let phase = i as f32 * std::f32::consts::TAU * hz / 48000.;
            re += frame[channel] * phase.cos();
            im += frame[channel] * phase.sin();
        }
        re.hypot(im) * 4. / out.len() as f32
    };
    let (left, right) = (gain(0, 440.), gain(1, 880.));
    println!("AAC-LC packets={} frames={} stereo_gain={left}/{right}", packets.len(), out.len() / 2);
    assert!(left > 0.2 && right > 0.15);
    assert!(gain(0, 880.) < left * 0.1 && gain(1, 440.) < right * 0.1);
}
