// The shared test allocator counts allocations on the calling thread.
#[path = "../../../platform/src/test_alloc.rs"]
mod test_alloc;

use makepad_opus::{Bandwidth, Channels, Decoder, Encoder, EncoderConfig, FrameSize, MAX_FRAME};

#[test]
fn encode_and_decode_do_not_allocate() {
    let mut encoder = Encoder::new(EncoderConfig {
        channels: Channels::Stereo,
        bandwidth: Bandwidth::Full,
        frame: FrameSize::Ms20,
        bitrate: 64_000,
    });
    let mut decoder = Decoder::new(Channels::Stereo);
    let mut seed = 1925_u32;
    let input: [f32; 2 * MAX_FRAME] = std::array::from_fn(|_| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed as i32 as f32 / i32::MAX as f32 * 0.2
    });
    let mut packet = [0; 160];
    let mut output = [0.0; 2 * MAX_FRAME];
    assert!(
        test_alloc::measured(|| {
            std::hint::black_box(Box::new([0_u8; 64]));
        }) > 0,
        "the test allocator must observe a known allocation"
    );
    let allocations = test_alloc::measured(|| {
        for _ in 0..100 {
            let bytes = encoder.encode(&input, &mut packet);
            assert_eq!(decoder.decode(&packet[..bytes], &mut output), Ok(MAX_FRAME));
            std::hint::black_box(&output);
        }
    });
    assert_eq!(allocations, 0, "100 frames after construction");
}

#[test]
fn decode_and_conceal_do_not_allocate() {
    let mut decoder = Decoder::new(Channels::Stereo);
    let mut encoder = Encoder::new(EncoderConfig {
        channels: Channels::Stereo,
        bandwidth: Bandwidth::Full,
        frame: FrameSize::Ms20,
        bitrate: 64_000,
    });
    let mut packet = [0; 160];
    let mut pcm = [0.0; 2 * MAX_FRAME];
    let input = std::array::from_fn::<_, { 2 * MAX_FRAME }, _>(|i| {
        (0.4 * (std::f64::consts::TAU * 440.0 * (i / 2) as f64 / 48000.0).sin()) as f32
    });
    let mut bytes = 0;
    for _ in 0..2 {
        bytes = encoder.encode(&input, &mut packet);
        decoder.decode(&packet[..bytes], &mut pcm).unwrap();
    }
    let mut silk_pcm = [0.0; 2 * 2880];
    let allocations = test_alloc::measured(|| {
        for _ in 0..10 {
            decoder.conceal(MAX_FRAME, &mut pcm);
            std::hint::black_box(&pcm);
        }
        decoder.decode(&[0x78], &mut pcm).unwrap();
        // Short real SILK payloads have no redundant CELT tail.
        for (toc, frames) in [(0x44, 480), (0x4c, 960), (0x54, 1920), (0x5c, 2880)] {
            assert_eq!(decoder.decode(&[toc, 0xb3, 0x18], &mut silk_pcm), Ok(frames));
            decoder.conceal(frames, &mut silk_pcm);
        }
        assert_eq!(decoder.decode(&packet[..bytes], &mut pcm), Ok(MAX_FRAME));
        decoder.conceal(MAX_FRAME, &mut pcm);
        // Both 5 ms redundant frames and the subsequent loss, in stereo output.
        for mut seed in [0xa686_bc3bu32, 0x1704_5e3b] {
            let mut redundant = [0; 513];
            redundant[0] = 0x48;
            for byte in &mut redundant[1..] {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *byte = (seed >> 24) as u8;
            }
            assert_eq!(decoder.decode(&redundant, &mut pcm), Ok(MAX_FRAME));
            decoder.conceal(MAX_FRAME, &mut pcm);
        }
        // 20 ms stereo hybrid. Each channel signals VAD, followed by its
        // LBRR flag: 1010 has neither copy and 1111 has both.
        let mut hybrid = [0; 97];
        hybrid[0] = 0x7c;
        let mut seed = 0xea3d_92a1u32;
        for byte in &mut hybrid[1..] {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *byte = (seed >> 24) as u8;
        }
        hybrid[1] = (hybrid[1] & 15) | 0xa0;
        assert_eq!(decoder.decode(&hybrid, &mut pcm), Ok(960));
        decoder.conceal(960, &mut pcm);
        for flags in [0xa0, 0xf0] {
            hybrid[1] = (hybrid[1] & 15) | flags;
            assert_eq!(decoder.decode_fec(&hybrid, 1440, &mut silk_pcm), Ok(1440));
            assert_ne!(decoder.final_range(), 0);
            assert_eq!(decoder.decode(&hybrid, &mut pcm), Ok(960));
        }
    });
    assert_eq!(allocations, 0, "all three modes, transitions, loss and in-band FEC");
}
