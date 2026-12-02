use super::*;
use crate::range::RangeDecoder;

fn random_bytes(seed: &mut u32, dst: &mut [u8]) {
    for b in dst {
        *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (*seed >> 24) as u8;
    }
}

fn control() -> DecControl {
    DecControl {
        channels_api: 1,
        channels_internal: 1,
        internal_rate: 16000,
        payload_ms: 20,
        prev_pitch_lag: 0,
    }
}

#[test]
fn the_resampler_carries_a_tone() {
    for rate in [8, 12, 16] {
        let mut resampler = resampler::Resampler::new(rate);
        let mut output = [0i16; 960];
        let mut input = [0i16; MAX_FRAME_LENGTH];
        let input = &mut input[..20 * rate];
        for (i, x) in input.iter_mut().enumerate() {
            *x = (10000.0 * (std::f64::consts::TAU * i as f64 / rate as f64).sin()).round() as i16;
        }
        for _ in 0..2 {
            assert_eq!(
                resampler.process(input, &mut output),
                input.len() * (48 / rate)
            );
        }
        // Project the settled output onto both quadratures of the 1 kHz tone.
        let mut re = 0.0;
        let mut im = 0.0;
        for (i, &x) in output.iter().enumerate() {
            let (sin, cos) = (std::f64::consts::TAU * i as f64 / 48.0).sin_cos();
            re += f64::from(x) * cos;
            im += f64::from(x) * sin;
        }
        let db = 20.0 * (2.0 * re.hypot(im) / (960.0 * 10000.0)).log10();
        assert!(db.abs() < 0.5, "{rate} kHz input: tone gain {db} dB");
    }
}

#[test]
fn silk_garbage_never_panics() {
    let mut seed = 0x194ac27;
    let mut bytes = [0; 128];
    let mut decoder = SilkDecoder::new();
    let mut out = [0; 1920];
    for i in 0..2000 {
        let mut c = DecControl {
            channels_api: 1 + (i / 24) % 2,
            channels_internal: 1 + (i / 12) % 2,
            payload_ms: [10, 20, 40, 60][(i / 3) % 4],
            internal_rate: [8000, 12000, 16000][i % 3],
            prev_pitch_lag: 0,
        };
        let len = (seed as usize) % (bytes.len() + 1);
        random_bytes(&mut seed, &mut bytes);
        let mut rd = RangeDecoder::new(&bytes[..len]);
        let mut written = 0;
        while written < c.payload_ms as usize * 48 {
            let samples = decoder
                .decode(&mut c, LostFlag::Good, written == 0, &mut rd, &mut out)
                .unwrap();
            assert_eq!(samples, c.payload_ms.min(20) as usize * 48, "packet {i}");
            written += samples;
        }
        assert_eq!(written, c.payload_ms as usize * 48);
    }
}

#[test]
fn a_reset_silk_decoder_is_a_new_one() {
    let mut seed = 0x7192;
    let mut bytes = [0; 96];
    let mut a = SilkDecoder::new();
    let mut b = SilkDecoder::new();
    let mut x = [0; 1920];
    let mut y = [0; 1920];
    let mut c = control();
    c.channels_api = 2;
    c.channels_internal = 2;
    c.payload_ms = 10;
    c.internal_rate = 8000;
    let mut missing = RangeDecoder::new(&[0]); // VAD and LBRR both absent, both channels.
    assert_eq!(
        a.decode(&mut c, LostFlag::Lbrr, true, &mut missing, &mut x),
        Ok(480)
    );
    assert!(x[..960].iter().all(|&sample| sample == 0));
    c.payload_ms = 20;
    c.internal_rate = 16000;
    random_bytes(&mut seed, &mut bytes);
    a.decode(
        &mut c,
        LostFlag::Good,
        true,
        &mut RangeDecoder::new(&bytes),
        &mut x,
    )
    .unwrap();
    a.decode(
        &mut c,
        LostFlag::Lost,
        true,
        &mut RangeDecoder::new(&[]),
        &mut x,
    )
    .unwrap();
    a.reset();
    for _ in 0..3 {
        random_bytes(&mut seed, &mut bytes);
        let mut ra = RangeDecoder::new(&bytes);
        let mut rb = RangeDecoder::new(&bytes);
        assert_eq!(
            a.decode(&mut c, LostFlag::Good, true, &mut ra, &mut x),
            Ok(960)
        );
        assert_eq!(
            b.decode(&mut c, LostFlag::Good, true, &mut rb, &mut y),
            Ok(960)
        );
        assert_eq!(x, y);
        assert_eq!(ra.rng(), rb.rng());
    }
}

#[test]
fn silk_concealment_fades_and_never_panics() {
    let mut decoder = SilkDecoder::new();
    let mut seed = 0xfe175;
    let mut bytes = [0; 80];
    let mut c = control();
    let mut pcm = [0; 960];
    for _ in 0..4 {
        random_bytes(&mut seed, &mut bytes);
        // Start the loss during speech. A quiet frame would train CNG, whose
        // independently sampled noise floor is checked by the CNG test.
        bytes[0] |= 0x80; // VAD flag of this one-channel, one-frame payload
        decoder
            .decode(
                &mut c,
                LostFlag::Good,
                true,
                &mut RangeDecoder::new(&bytes),
                &mut pcm,
            )
            .unwrap();
    }
    assert_ne!(decoder.channels[0].prev_signal, 0);
    let mut previous = i64::MAX;
    for i in 0..10 {
        let mut dec = RangeDecoder::new(&[]);
        let before = (dec.rng(), dec.tell());
        assert_eq!(
            decoder.decode(&mut c, LostFlag::Lost, true, &mut dec, &mut pcm),
            Ok(960)
        );
        assert_eq!(before, (dec.rng(), dec.tell()));
        let energy: i64 = pcm.iter().map(|&x| i64::from(x).pow(2)).sum();
        if i == 0 {
            assert!(energy > 0);
        }
        assert!(energy <= previous, "loss {i}: {energy} after {previous}");
        previous = energy;
    }
}

#[test]
fn comfort_noise_stays_bounded() {
    let mut ch = Channel::new();
    ch.params.nb_subfr = 4;
    ch.set_fs(16);
    let mut ctrl = DecoderControl::default();
    ctrl.gains_q16.fill(32 << 16);
    for i in 0..MAX_LPC_ORDER {
        ch.params.prev_nlsf_q15[i] = (1927 * (i + 1)) as i16;
    }
    let mut seed = 189344;
    for x in &mut ch.exc_q14 {
        seed = macros::silk_rand(seed);
        *x = (seed >> 17) << 1;
    }
    let mut frame = [0; MAX_FRAME_LENGTH];
    for _ in 0..12 {
        ch.comfort_noise(&ctrl, &mut frame);
    }
    assert!(frame.iter().all(|&x| x == 0));
    ch.params.loss_cnt = 1;
    for _ in 0..10 {
        frame.fill(0);
        ch.comfort_noise(&ctrl, &mut frame);
        let peak = frame.iter().map(|&x| i32::from(x).abs()).max().unwrap();
        assert!(
            (1..128).contains(&peak),
            "CNG peak {peak} for gain 32 and bounded excitation"
        );
    }
}
