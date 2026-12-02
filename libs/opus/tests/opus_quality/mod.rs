// Signals, configurations and measures shared by the quality tests.
#[path = "../../../audio_encode/tests/common/mod.rs"]
mod common;

use makepad_audio_decode::vorbis::mdct::window;
use makepad_audio_encode::mdct::MdctFwd;
use makepad_opus::{
    Bandwidth, Channels, Decoder, Encoder, EncoderConfig, FrameSize, LOOKAHEAD, MAX_FRAME, RATE,
};
use std::f64::consts::{PI, TAU};

pub(crate) const RUNGS: [u32; 4] = [48_000, 64_000, 96_000, 128_000];
pub(crate) const SIGNALS: [&str; 6] = [
    "music",
    "dense",
    "click_train",
    "hard_pan",
    "centred",
    "noise_bursts",
];
pub(crate) const BANDS: usize = common::BANDS;

pub(crate) fn signal(name: &str) -> Vec<f32> {
    match name {
        "music" => common::music(RATE, 2, 1.0),
        "dense" => common::dense(RATE, 1.0),
        "click_train" => common::click_train(),
        "hard_pan" => common::hard_pan(),
        "centred" => common::centred(),
        "noise_bursts" => common::noise_bursts(),
        _ => unreachable!(),
    }
}

// Eight 250 ms syllables. A glottal pulse excites three cascaded two-pole
// resonators. Their radii set the bandwidths and their angles set the formants.
pub(crate) fn speech() -> Vec<f32> {
    const FORMANTS: [[f64; 3]; 3] = [
        [700., 1220., 2600.],
        [300., 2300., 3000.],
        [350., 800., 2400.],
    ];
    let rate = f64::from(RATE);
    let ms = RATE as usize / 1000;
    let syllable = 250 * ms;
    let voiced_end = syllable - 60 * ms;
    let fricative = voiced_end + 10 * ms..syllable - 10 * ms;
    let mut voiced = vec![0.; 8 * syllable];
    let mut frication = vec![0.; voiced.len()];
    let mut phase = 1.;
    let mut seed = 0x853c49e6748fea9bu64;

    // A seeded random-phase band of 1024-sample Fourier components, 4–8 kHz.
    let mut noise = [0.0; 1024];
    for bin in 86..=170 {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        let angle =
            TAU * (seed.wrapping_mul(0x2545f4914f6cdd1d) >> 11) as f64 / (1u64 << 53) as f64;
        for (i, x) in noise.iter_mut().enumerate() {
            *x += (TAU * (bin * i) as f64 / 1024. + angle).cos();
        }
    }
    for s in 0..8 {
        let poles = std::array::from_fn::<_, 3, _>(|j| {
            let radius = (-PI * [80., 90., 120.][j] / rate).exp();
            let a = 2. * radius * (TAU * FORMANTS[s % 3][j] / rate).cos();
            (a, radius * radius, 1. - a + radius * radius)
        });
        let mut memory = [[0.; 2]; 3];
        for i in 0..syllable {
            let at = s * syllable + i;
            let t = at as f64 / rate;
            let f0 = if t < 1. {
                100. + 80. * t
            } else {
                180. - 60. * (t - 1.)
            };
            let mut pulse = 0.;
            if phase >= 1. {
                phase -= 1.;
                pulse = 1.;
            }
            phase += f0 / rate;
            if i < voiced_end {
                for ((a, r2, gain), mem) in poles.iter().zip(&mut memory) {
                    pulse = gain * pulse + a * mem[0] - r2 * mem[1];
                    *mem = [pulse, mem[0]];
                }
                let ramp = i.min(voiced_end - 1 - i).min(10 * ms) as f64 / (10 * ms) as f64;
                voiced[at] = pulse * (0.5 - 0.5 * (PI * ramp).cos());
            } else if s % 2 == 1 && fricative.contains(&i) {
                // 40 ms of frication centred in every other gap, with 2 ms ramps.
                let ramp = (i - fricative.start).min(fricative.end - 1 - i).min(2 * ms) as f64
                    / (2 * ms) as f64;
                frication[at] = noise[at % noise.len()] * (0.5 - 0.5 * (PI * ramp).cos());
            }
        }
    }
    let peak = |x: &[f64]| x.iter().fold(0.0f64, |p, x| p.max(x.abs()));
    let voice_gain = 10f64.powf(-12. / 20.) / peak(&voiced);
    let noise_gain = 0.3 * 10f64.powf(-12. / 20.) / peak(&frication);
    voiced
        .into_iter()
        .zip(frication)
        .map(|(v, f)| (v * voice_gain + f * noise_gain) as f32)
        .collect()
}

pub(crate) fn share(bitrate: u32) -> EncoderConfig {
    EncoderConfig {
        channels: Channels::Stereo,
        bandwidth: Bandwidth::Full,
        frame: FrameSize::Ms20,
        bitrate,
    }
}

pub(crate) fn voice() -> EncoderConfig {
    EncoderConfig {
        channels: Channels::Mono,
        bandwidth: Bandwidth::Wide,
        frame: FrameSize::Ms20,
        bitrate: 32_000,
    }
}

fn decode_aligned(config: EncoderConfig, pcm: &[f32]) -> Vec<f32> {
    let channels = config.channels as usize;
    let n = config.frame as usize * channels;
    let delay = LOOKAHEAD * channels;
    assert_eq!(pcm.len() % channels, 0);
    let mut enc = Encoder::new(config);
    let mut dec = Decoder::new(config.channels);
    let mut packet = [0; 1276];
    let mut tail = [0.; 2 * MAX_FRAME];
    let mut output = [0.; 2 * MAX_FRAME];
    let mut aligned = Vec::with_capacity(pcm.len());
    // A zero-padded final packet drains the lookahead, retaining both ends of the signal.
    for at in (0..pcm.len() + delay).step_by(n) {
        let input = if at + n <= pcm.len() {
            &pcm[at..at + n]
        } else {
            tail.fill(0.);
            let rest = &pcm[at.min(pcm.len())..];
            tail[..rest.len()].copy_from_slice(rest);
            &tail[..n]
        };
        let len = enc.encode(input, &mut packet);
        assert_eq!(len, enc.packet_bytes(), "{config:?} sample {at}");
        assert_eq!(
            packet[0],
            if channels == 1 { 0xb8 } else { 0xfc },
            "{config:?} sample {at}"
        );
        assert_eq!(
            dec.decode(&packet[..len], &mut output[..n]),
            Ok(config.frame as usize)
        );
        assert_eq!(
            enc.final_range(),
            dec.final_range(),
            "{config:?} sample {at}"
        );
        aligned.extend_from_slice(&output[delay.saturating_sub(at)..n.min(pcm.len() + delay - at)]);
    }
    assert_eq!(aligned.len(), pcm.len());
    assert!(aligned.iter().all(|x| x.is_finite()));
    aligned
}

pub(crate) struct Measures {
    pub(crate) nmr: common::Nmr,
    pub(crate) clicks: Option<[f64; 4]>,
    pub(crate) reference_image: Option<[f64; BANDS]>,
    pub(crate) decoded_image: Option<[f64; BANDS]>,
    // Bands without reference energy (or outside the voice passband) are undefined.
    pub(crate) energy_db: Vec<[Option<f64>; BANDS]>,
}

fn voice_band_totals(pcm: &[f32]) -> [f64; BANDS] {
    // Same MDCT, window, hop and third-octave edges as the common measures.
    // Clip the two boundary bands to 300 and 7000 Hz for the phone configuration.
    const BLOCK: usize = 2048;
    let edges = common::band_edges().map(|edge| edge.clamp(13, 299));
    let win = window(BLOCK);
    let mut mdct = MdctFwd::new(BLOCK);
    let mut time = [0.; BLOCK];
    let mut spec = [0.; BLOCK / 2];
    let mut totals = [0.; BANDS];
    for frame in pcm.windows(BLOCK).step_by(BLOCK / 2) {
        for ((x, &s), &w) in time.iter_mut().zip(frame).zip(&win) {
            *x = s * w;
        }
        mdct.mdct(&time, &mut spec);
        for (b, sum) in totals.iter_mut().enumerate() {
            *sum += spec[edges[b]..edges[b + 1]]
                .iter()
                .map(|&x| f64::from(x).powi(2))
                .sum::<f64>();
        }
    }
    totals
}

pub(crate) fn measure(name: &str, config: EncoderConfig, pcm: &[f32]) -> Measures {
    let decoded = decode_aligned(config, pcm);
    if config.channels == Channels::Mono {
        let stereo = |mono: &[f32]| mono.iter().flat_map(|&x| [x, x]).collect::<Vec<_>>();
        let nmr = common::nmr(&stereo(pcm), &stereo(&decoded));
        let reference = voice_band_totals(pcm);
        let output = voice_band_totals(&decoded);
        let db = std::array::from_fn(|i| {
            (reference[i] > 0.).then(|| 10. * (output[i] / reference[i]).log10())
        });
        return Measures {
            nmr,
            clicks: None,
            reference_image: None,
            decoded_image: None,
            energy_db: vec![db],
        };
    }
    let energy_db = (0..2)
        .map(|c| {
            common::band_energy_db(pcm, &decoded, c).map(|db| {
                // 0/0 or positive energy over zero has no reference ratio. A real
                // band lost entirely is -infinity and must remain visible.
                (!db.is_nan() && db != f64::INFINITY).then_some(db)
            })
        })
        .collect();
    Measures {
        nmr: common::nmr(pcm, &decoded),
        clicks: (name == "click_train").then(|| common::pre_echo(pcm, &decoded)),
        reference_image: Some(common::stereo_image(pcm)),
        decoded_image: Some(common::stereo_image(&decoded)),
        energy_db,
    }
}
