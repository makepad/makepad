use super::tables::{LONGEST_CODE, PACKINGS, RATE_BANDS, SCALEFACTOR_BOOK, SPECTRAL_BOOKS};
use super::units::{Bits, Random, Units};
use super::{AacConfig, AacDecoder, FRAME_SAMPLES};
use crate::AudioError;

fn config(rate_index: usize, channels: usize) -> AacConfig {
    let mut asc = Bits::default();
    asc.put(5, 2);
    asc.put(4, rate_index);
    asc.put(4, channels);
    asc.put(3, 0);
    AacConfig::parse(&asc.bytes).unwrap()
}

/// A 48 kHz config whose program has `counts` of front, side, back and effects channels, and first
/// `elements`: whether each is a pair, and its tag.
fn program_config(counts: [usize; 4], elements: &[(usize, usize)]) -> Vec<u8> {
    let [front, side, back, lfe] = counts;
    let mut asc = Bits::default();
    for (bits, value) in [
        (5, 2), (4, 3), (4, 0), (3, 0), (4, 0), (2, 1), (4, 3), (4, front), (4, side), (4, back), (2, lfe), (3, 0), (4, 0), (3, 0),
    ] {
        asc.put(bits, value);
    }
    for &(pair, tag) in elements { asc.put(5, pair << 4 | tag); }
    for _ in 0..lfe { asc.put(4, 0); }
    asc.bytes.extend([0; 2]);
    asc.bytes
}

#[test]
fn every_codebook_is_a_complete_code_of_all_its_symbols() {
    let sizes = PACKINGS.map(|p| usize::from(p.base).pow(p.lines as u32));
    for (book, size) in SPECTRAL_BOOKS.iter().zip(sizes).chain([(&SCALEFACTOR_BOOK, 121)]) {
        assert!(book.counts.len() <= LONGEST_CODE as usize);
        let kraft: u32 = (1..).zip(book.counts).map(|(len, &n)| u32::from(n) << (LONGEST_CODE - len)).sum();
        assert_eq!(kraft, 1 << LONGEST_CODE, "a code of {size} symbols");
        let mut symbols = book.symbols.to_vec();
        symbols.sort_unstable();
        assert!(symbols.iter().copied().eq(0..size as u16), "the symbols of a code of {size}");
    }
}

#[test]
fn bands_ascend_in_groups_of_four_lines_to_the_end_of_the_window() {
    for bands in &RATE_BANDS {
        for (edges, end, tns) in [(bands.long, 1024, bands.tns_long), (bands.short, 128, bands.tns_short)] {
            assert!(edges[0] == 0 && *edges.last().unwrap() == end && tns < edges.len());
            assert!(edges.windows(2).all(|w| w[0] < w[1] && w[1] - w[0] <= 96 && w[0] % 4 == 0));
        }
    }
}

#[test]
fn a_config_gives_the_low_complexity_stream_or_says_what_it_is() {
    let format = |bytes: &[u8]| AacConfig::parse(bytes).map(|c| (c.sample_rate(), c.channels(), c.band_index));
    assert_eq!(format(&[0x11, 0x90]), Ok((48_000, 2, 3)));
    assert_eq!(format(&[0x12, 0x08, 0x56, 0xe5, 0x98]), Ok((44_100, 1, 4)), "an SBR extension after the config");
    // 44056 Hz in 24 bits, stereo.
    assert_eq!(format(&[0x17, 0x80, 0x56, 0x0c, 0x10]), Ok((44_056, 2, 4)));
    // SBR and PS around a 24 kHz mono core.
    for object in [5, 29] {
        let mut asc = Bits::default();
        for (bits, value) in [(5, object), (4, 6), (4, 1), (4, 3), (5, 2), (3, 0)] { asc.put(bits, value); }
        assert_eq!(format(&asc.bytes), Ok((24_000, 1, 6)));
    }
    // Programs instead of a channel configuration.
    const LEFT_RIGHT: &[(usize, usize)] = &[(0, 1), (0, 2)];
    let beyond = Err(AudioError::Unsupported("AAC program other than front mono or stereo"));
    for (counts, elements, wanted) in [
        ([1, 0, 0, 0], &[(0, 0)][..], Ok((48_000, 1, 3))),
        ([1, 0, 0, 0], &[(1, 0)], Ok((48_000, 2, 3))),
        ([2, 0, 0, 0], LEFT_RIGHT, Ok((48_000, 2, 3))),
        ([2, 0, 0, 0], &[(0, 1), (0, 1)], beyond.clone()),
        ([2, 0, 0, 0], &[(0, 1), (1, 1)], beyond.clone()),
        ([3, 0, 0, 0], &[(0, 1), (0, 2), (0, 3)], beyond.clone()),
        ([1, 1, 0, 0], LEFT_RIGHT, beyond.clone()),
        ([0, 0, 1, 0], &[(1, 0)], beyond.clone()),
        ([1, 0, 0, 1], &[(1, 0)], beyond.clone()),
        ([0, 0, 0, 0], &[], beyond),
    ] {
        assert_eq!(format(&program_config(counts, elements)), wanted, "{counts:?} {elements:?}");
    }
    // The table's lowest and highest rate in 24 bits, and what lies beyond.
    for (rate, wanted) in [
        (1, None), (7_349, None), (7_350, Some(11)), (48_000, Some(3)), (96_000, Some(0)), (96_001, None), (0xff_ffff, None),
    ] {
        let mut asc = Bits::default();
        for (bits, value) in [(5, 2), (4, 15), (24, rate), (4, 2), (3, 0)] { asc.put(bits, value); }
        assert_eq!(format(&asc.bytes), wanted.map(|row| (rate as u32, 2, row)).ok_or(AudioError::BadHeader("AAC sampling rate")));
    }
    assert_eq!(format(&[0x11, 0x91, 0]), Ok((48_000, 2, 3)), "an extension flag and the bit it announces");
    for (bytes, error) in [
        (&[0x11, 0x91][..], AudioError::Truncated),
        (&[], AudioError::Truncated),
        (&[0x11], AudioError::Truncated),
        (&[0x17, 0x80, 0x56], AudioError::Truncated),
        (&[0x09, 0x90], AudioError::Unsupported("AAC object type other than LC")),
        (&[0x11, 0x94], AudioError::Unsupported("AAC frames of 960 samples")),
        (&[0x11, 0xb0], AudioError::Unsupported("AAC with more than two channels")),
        (&[0x16, 0x90], AudioError::BadHeader("AAC sampling frequency index")),
    ] {
        assert_eq!(format(bytes), Err(error), "{bytes:02x?}");
    }
}

/// A single channel with one line, from a pulse: amplitude 8 at line 2, which the standard subtracts
/// from a silent line. Both the level and the wave follow from the standard's formulas.
#[test]
fn a_line_is_the_standards_cosine_at_the_standards_level() {
    use std::f64::consts::PI;
    const GAIN: usize = 170;
    let mut b = Bits::default();
    for (bits, value) in [
        (3, 0), (4, 0), (8, GAIN), (4, 0), (6, 1), (1, 0), // a long sine window with one band
        (4, 1), (5, 1), (1, 0), // codebook 1, the global gain
        (1, 1), (2, 0), (6, 0), (5, 2), (4, 8), (2, 0), // one pulse, no TNS or gain control
        (1, 0), (3, 7),
    ] {
        b.put(bits, value);
    }
    let mut pcm = Vec::new();
    AacDecoder::new(config(3, 1)).decode_into(&b.bytes, &mut pcm).unwrap();
    assert_eq!(pcm.len(), FRAME_SAMPLES);
    let line = -(8f64.powf(4.0 / 3.0)) * 2f64.powf(0.25 * (GAIN as f64 - 100.0));
    for (n, &sample) in pcm.iter().enumerate() {
        let window = (PI / 2048.0 * (n as f64 + 0.5)).sin();
        let wave = line * (2.0 * PI / 2048.0 * (n as f64 + 512.5) * 2.5).cos() * 2.0 / 2048.0;
        let wanted = window * wave / 32_768.0;
        assert!((f64::from(sample) - wanted).abs() < 1e-7, "sample {n}: {sample}, not {wanted}");
    }
}

/// A unit of single channels and pairs, all silent, with the tags given.
fn silent_unit(elements: &[(usize, usize)]) -> Vec<u8> {
    let mut b = Bits::default();
    for &(pair, tag) in elements {
        for (bits, value) in [(3, pair), (4, tag)] { b.put(bits, value); }
        if pair == 1 { b.put(1, 0); }
        // Gain, a long window without bands, no tools.
        for _ in 0..=pair { b.put(8 + 4 + 6 + 1 + 3, 0); }
    }
    b.put(3, 7);
    b.bytes
}

/// The channels come in the elements the config has: with the tags of its program, in its order.
#[test]
fn a_unit_has_the_elements_of_its_config() {
    let program = |elements: &[(usize, usize)]| AacConfig::parse(&program_config([elements.len(), 0, 0, 0], elements)).unwrap();
    let singles: &[(usize, usize)] = &[(0, 1), (0, 2)];
    for (config, unit, fits) in [
        (config(3, 1), &[(0, 9)][..], true),
        (config(3, 2), &[(1, 9)], true),
        (config(3, 2), singles, false),
        (config(3, 2), &[(0, 0)], false),
        (config(3, 1), singles, false),
        (config(3, 1), &[(1, 0)], false),
        (config(3, 1), &[], false),
        (program(&[(1, 4)]), &[(1, 4)], true),
        (program(&[(1, 4)]), &[(1, 5)], false),
        (program(&[(1, 4)]), singles, false),
        (program(&[(0, 3)]), &[(0, 3)], true),
        (program(&[(0, 3)]), &[(0, 0)], false),
        (program(singles), singles, true),
        (program(singles), &[(0, 2), (0, 1)], false),
        (program(singles), &[(0, 1)], false),
        (program(singles), &[(1, 1)], false),
    ] {
        let mut pcm = Vec::new();
        let result = AacDecoder::new(config).decode_into(&silent_unit(unit), &mut pcm);
        assert_eq!((result.is_ok(), pcm.len()), (fits, if fits { FRAME_SAMPLES * usize::from(config.channels()) } else { 0 }), "{unit:?} in {config:?}");
    }
}

/// The decoder has a channel for every element its config can let through, whatever a unit brings.
#[test]
fn a_config_has_the_channels_of_its_program() {
    let program = |elements: &[(usize, usize)]| AacConfig::parse(&program_config([elements.len(), 0, 0, 0], elements)).unwrap();
    let layouts: [&[(usize, usize)]; 6] = [&[], &[(0, 1)], &[(1, 1)], &[(0, 1), (0, 2)], &[(0, 1), (1, 2)], &[(1, 1), (1, 2)]];
    for (config, channels) in [
        (config(3, 1), 1), (config(3, 2), 2), (program(layouts[1]), 1), (program(layouts[2]), 2), (program(layouts[3]), 2),
    ] {
        let mut decoder = AacDecoder::new(config);
        assert_eq!((config.channels(), decoder.config().channels(), decoder.channels.len()), (channels, channels, usize::from(channels)));
        for unit in layouts {
            let mut pcm = Vec::new();
            let fits = decoder.decode_into(&silent_unit(unit), &mut pcm).is_ok();
            assert_eq!(pcm.len(), if fits { FRAME_SAMPLES * usize::from(channels) } else { 0 }, "{unit:?} in {config:?}");
        }
    }
}

#[test]
fn reserved_bits_and_sections_without_bands_are_refused() {
    let decode = |reserved: usize, bands: usize, sections: &[usize]| {
        let mut b = Bits::default();
        for (bits, value) in [(3, 0), (4, 0), (8, 0), (1, reserved), (3, 0), (6, bands), (1, 0)] { b.put(bits, value); }
        for &length in sections {
            b.put(4, 0);
            for _ in 0..length / 31 { b.put(5, 31); }
            b.put(5, length % 31);
        }
        for (bits, value) in [(3, 0), (3, 7)] { b.put(bits, value); }
        AacDecoder::new(config(3, 1)).decode_into(&b.bytes, &mut Vec::new())
    };
    assert_eq!(decode(0, 40, &[9, 31]), Ok(()), "a length of 31 ends with a zero");
    assert_eq!(decode(1, 40, &[40]), Err(AudioError::Corrupt("AAC reserved window bit")));
    assert_eq!(decode(0, 40, &[9, 0, 31]), Err(AudioError::Corrupt("AAC section without bands")));
}

/// Ten noise bands in both channels, the right one's twice as loud: marked, they are the same noise.
#[test]
fn marked_noise_bands_share_their_noise() {
    let pair = |mask: usize| {
        let mut b = Bits::default();
        for (bits, value) in [(3, 1), (4, 0), (1, 1), (4, 0), (6, 10), (1, 0), (2, mask)] { b.put(bits, value); }
        for energy in [266, 270] {
            // The other bands' energies do not differ from the first: each is a single zero bit.
            for (bits, value) in [(8, 140), (4, 13), (5, 10), (9, energy), (9, 0), (3, 0)] { b.put(bits, value); }
        }
        b.put(3, 7);
        let mut pcm = Vec::new();
        AacDecoder::new(config(3, 2)).decode_into(&b.bytes, &mut pcm).unwrap();
        assert!(pcm.iter().any(|s| s.abs() > 1e-3));
        pcm.chunks_exact(2).all(|f| (f[1] - 2.0 * f[0]).abs() < 1e-5)
    };
    assert_eq!([0, 2].map(pair), [false, true]);
}

#[test]
fn every_tool_at_every_rate_decodes_and_a_reset_starts_over() {
    for rate_index in 0..RATE_BANDS.len() {
        for channels in 1..=2 {
            let mut units = Units::new((rate_index * 2 + channels) as u64, rate_index, channels);
            units.noise = rate_index == 3;
            let units: Vec<_> = (0..6).map(|_| units.unit()).collect();
            let mut decoder = AacDecoder::new(config(rate_index, channels));
            let decode = |decoder: &mut AacDecoder| {
                let mut pcm = Vec::new();
                for unit in &units { decoder.decode_into(unit, &mut pcm).unwrap(); }
                pcm
            };
            let pcm = decode(&mut decoder);
            assert_eq!(pcm.len(), units.len() * FRAME_SAMPLES * channels);
            assert!(pcm.iter().any(|s| s.abs() > 1e-3) && pcm.iter().all(|s| s.is_finite()));
            decoder.reset();
            // The noise goes on from where it was.
            assert!(rate_index == 3 || decode(&mut decoder) == pcm);
        }
    }
}

/// Fill elements of 14 bytes, the least the long count can say, and of none, around a silent channel.
#[test]
fn fill_elements_of_every_count_form_are_skipped() {
    let mut b = Bits::default();
    for (bits, value) in [(3, 6), (4, 15), (8, 0)] { b.put(bits, value); }
    for _ in 0..14 { b.put(8, 0xff); }
    for (bits, value) in [(3, 6), (4, 0), (3, 0), (4, 0), (8, 0), (4, 0), (6, 0), (1, 0), (3, 0), (3, 7)] { b.put(bits, value); }
    let mut pcm = Vec::new();
    AacDecoder::new(config(3, 1)).decode_into(&b.bytes, &mut pcm).unwrap();
    assert_eq!(pcm, [0.0; FRAME_SAMPLES]);
}

/// Units that fail only once most of them has been read or played leave the stream's overlap, window
/// shape and noise as they were.
#[test]
fn a_refused_unit_leaves_no_trace_in_the_ones_after() {
    // One channel: a line at the highest gain, or noise.
    enum Kind { LoudLong, LoudLastWindow, Noise }
    let put_channel = |b: &mut Bits, kind: Kind| {
        let (gain, noise) = if matches!(kind, Kind::Noise) { (140, true) } else { (255, false) };
        b.put(8, gain);
        if matches!(kind, Kind::LoudLastWindow) {
            // Eight short Kaiser windows of one band, the first seven silent, the last a group by itself.
            for (bits, value) in [(1, 0), (2, 2), (1, 1), (4, 1), (7, 0b111_1110), (4, 0), (3, 1), (4, 1), (3, 1)] { b.put(bits, value); }
        } else {
            for (bits, value) in [(1, 0), (2, 0), (1, 1), (6, 1), (1, 0), (4, if noise { 13 } else { 1 }), (5, 1)] { b.put(bits, value); }
        }
        // The scale: noise starts from its own energy, a line from the gain.
        if noise { b.put(9, 266) } else { b.put(1, 0) }
        b.put(3, 0);
        // The first symbol is -1 in all four lines.
        if !noise { b.put_symbol(&SPECTRAL_BOOKS[0], 0); }
    };
    let last_of = |channels: usize, kind: Kind, end: usize| {
        let mut b = Bits::default();
        for (bits, value) in [(3, channels - 1), (4, 0)] { b.put(bits, value); }
        if channels == 2 {
            b.put(1, 0);
            put_channel(&mut b, Kind::Noise);
        }
        put_channel(&mut b, kind);
        b.put(3, end);
        b.bytes
    };
    for channels in 1..=2 {
        let mut units = Units::new(channels as u64 + 70, 3, channels);
        units.noise = true;
        let units: Vec<_> = (0..8).map(|_| units.unit()).collect();
        let level = AudioError::Corrupt("AAC sample level");
        let damaged = [
            (last_of(channels, Kind::LoudLong, 7), level.clone()),
            (last_of(channels, Kind::LoudLastWindow, 7), level),
            (last_of(channels, Kind::Noise, 2), AudioError::Unsupported("AAC coupling channel")),
        ];
        let mut whole = Vec::new();
        let mut decoder = AacDecoder::new(config(3, channels));
        for unit in &units { decoder.decode_into(unit, &mut whole).unwrap(); }
        assert!(whole.iter().any(|s| s.abs() > 1e-3));
        for (bad, error) in &damaged {
            let (mut decoder, mut pcm) = (AacDecoder::new(config(3, channels)), Vec::new());
            for unit in &units {
                assert_eq!(decoder.decode_into(bad, &mut pcm).as_ref(), Err(error));
                decoder.decode_into(unit, &mut pcm).unwrap();
            }
            assert!(pcm == whole, "{channels} channels after {error:?}");
        }
    }
}

/// Cut short or with flipped bits: an error or 1024 frames, and never a panic or a wild sample. An error
/// adds nothing, and the units after it play as if the damaged one had not been there.
#[test]
fn damaged_units_are_refused_whole() {
    let mut random = Random(0x6d61_6b65_7061_6421);
    for channels in 1..=2 {
        let mut units = Units::new(channels as u64 + 40, 3, channels);
        let units: Vec<_> = (0..12).map(|_| units.unit()).collect();
        let mut whole = Vec::new();
        let mut decoder = AacDecoder::new(config(3, channels));
        for unit in &units { decoder.decode_into(unit, &mut whole).unwrap(); }

        let (mut decoder, mut pcm) = (AacDecoder::new(config(3, channels)), Vec::new());
        for unit in &units {
            for _ in 0..12 {
                let cut = random.below(unit.len());
                assert!(decoder.decode_into(&unit[..cut], &mut pcm).is_err(), "{cut} of {} bytes", unit.len());
            }
            decoder.decode_into(unit, &mut pcm).unwrap();
        }
        assert_eq!(pcm, whole);

        let mut refused = 0;
        for unit in units.iter().cycle().take(200) {
            let mut unit = unit.clone();
            for _ in 0..1 + random.below(4) {
                let bit = random.below(8 * unit.len().min(64));
                unit[bit / 8] ^= 0x80 >> (bit % 8);
            }
            pcm.clear();
            match decoder.decode_into(&unit, &mut pcm) {
                Ok(()) => assert_eq!(pcm.len(), FRAME_SAMPLES * channels),
                Err(_) => {
                    refused += 1;
                    assert!(pcm.is_empty());
                }
            }
            assert!(pcm.iter().all(|s| s.abs() <= 4.0));
        }
        assert!(refused > 0);
        for _ in 0..200 {
            let junk: Vec<u8> = (0..random.below(400)).map(|_| random.below(256) as u8).collect();
            let _ = decoder.decode_into(&junk, &mut pcm);
        }
    }
}
