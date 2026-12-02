use super::*;
#[path = "../examples/probe.rs"]
mod probe;
use probe::{compare_rates, decay, fitted, halo, median, note, passage, piano, RATE};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! { static ALLOCS: Cell<Option<usize>> = const { Cell::new(None) }; }
struct Counting;
#[global_allocator]
static COUNTING: Counting = Counting;
fn count() {
    ALLOCS.with(|c| {
        if let Some(n) = c.get() {
            c.set(Some(n + 1))
        }
    });
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        count();
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        count();
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, s: usize) -> *mut u8 {
        count();
        System.realloc(p, l, s)
    }
}

#[test]
fn rt_zero_alloc_and_chunk_invariance() {
    use PianoEvent::*;
    let events = [
        (
            0,
            NoteOn {
                key: 36,
                velocity: 80,
            },
        ),
        (3, Sustain { value: 0.72 }),
        (17, Sostenuto { on: true }),
        (31, NoteOff { key: 36 }),
        (
            65,
            NoteOn {
                key: 36,
                velocity: 92,
            },
        ),
        (89, SoftPedal { on: true }),
        (222, AllSoundOff),
        (
            228,
            NoteOn {
                key: 81,
                velocity: 106,
            },
        ),
        (246, Sustain { value: 0.3 }),
        (880, NoteOff { key: 81 }),
        (990, Sostenuto { on: false }),
    ];
    let mut p = ConcertPiano::new(RATE as f32);
    let mut reference = None;
    for chunk in [512, 1, 17, 64, 128] {
        let (mut l, mut r) = (vec![0.; 2048], vec![0.; 2048]);
        p.reset();
        let mut batch = [TimedEvent {
            offset: 0,
            event: AllSoundOff,
        }; 10];
        for pos in (0..l.len()).step_by(chunk) {
            let end = (pos + chunk).min(l.len());
            let mut used = 0;
            for &(sample, event) in &events {
                if sample >= pos && sample < end {
                    batch[used] = TimedEvent {
                        offset: (sample - pos) as u32,
                        event,
                    };
                    used += 1;
                }
            }
            ALLOCS.with(|c| c.set(Some(0)));
            p.process(&batch[..used], &mut l[pos..end], &mut r[pos..end]);
            assert_eq!(
                ALLOCS.with(|c| c.replace(None)),
                Some(0),
                "heap operations during callback"
            );
        }
        if let Some((a, b)) = &reference {
            let first = l
                .iter()
                .zip(a)
                .zip(r.iter().zip(b))
                .position(|((x, y), (z, w))| x != y || z != w);
            assert_eq!(first, None, "output differed with host chunk {chunk}");
        } else {
            reference = Some((l, r));
        }
    }
}

#[test]
fn sample_rate_invariance_44k_48k_96k_192k() {
    let mut reference = piano(RATE);
    for rate in [44100., 96000., 192000.] {
        let mut p = piano(rate);
        for k in [21, 29, 36, 60, 81, 108] {
            let f = p.scale[(k - 21) as usize];
            let a = note(&mut reference, k, 68, 0.31, false, None);
            let b = note(&mut p, k, 68, 0.31, false, None);
            let (bands, cents) = compare_rates(&a, &b, &f);
            assert!(cents <= 0.2, "key {k} at {rate}: pitch difference {cents} cents");
            for (a, b) in bands {
                assert!((a - b).abs() <= 0.5, "key {k} at {rate}: band {a} vs {b} dB");
            }
        }
    }
}

#[test]
fn all_88_keys_finite_and_regulated_evenness() {
    let mut p = piano(RATE);
    for (midi, length, b) in [
        (21, 2.08, 1.35e-4),
        (36, 1.65, 5.0e-5),
        (48, 1.10, 1.2e-4),
        (60, 0.62, 3.4e-4),
        (108, 0.052, 0.015),
    ] {
        let k = p.scale[(midi - 21) as usize];
        assert!(
            (k.length - length).abs() < 1e-10 && (k.b / b - 1.).abs() < 0.015,
            "scale geometry at {midi}"
        );
    }
    let mut last = None;
    for k in 21..=108 {
        let a = note(&mut p, k, 80, 0.31, false, None);
        assert!(
            a.l.iter().chain(&a.r).all(|x| x.is_finite() && !x.is_subnormal()),
            "key {k}: invalid samples"
        );
        let level = a.level(0.02, 0.30);
        assert!(level > -65. && level < -10., "key {k}: {level} dBFS");
        if let Some(prev) = last {
            assert!(
                (level - prev as f64).abs() < 4.,
                "adjacent keys at {k}: {prev} to {level} dBFS"
            );
        }
        last = Some(level);
    }
}

#[test]
fn warm_body_and_even_fundamentals() {
    let mut p = piano(RATE);
    let mut power = [0.; 7];
    for anchor in [36, 48, 60, 67, 72] {
        let mut previous: Option<f64> = None;
        for k in anchor - 1..=anchor + 1 {
            let key = p.scale[(k - 21) as usize];
            let a = note(&mut p, k, 72, 0.32, false, None);
            let (bands, partials) = probe::voicing(&a, &key);
            let fundamental = 10. * partials[0].log10();
            if let Some(level) = previous {
                assert!((fundamental - level).abs() < 3., "key {k}: {level} to {fundamental} dBFS");
            }
            previous = Some(fundamental);
            if k == anchor {
                for (sum, band) in power.iter_mut().zip(bands) {
                    *sum += band;
                }
            }
        }
    }
    let total = power.iter().sum::<f64>();
    let shares = power.map(|v| 10. * (v / total).log10());
    assert!(shares[1] > -8. && shares[2] > -6. && shares[3] < -6.,
        "dry v72 anchor sequence, 20 Hz to 12 kHz band shares {shares:.2?} dB");
}

#[test]
fn velocity_monotonic_loudness_and_brightness() {
    let mut p = piano(RATE);
    for k in [21, 24, 36, 48, 60, 72, 81, 84, 96, 108] {
        let mut previous = (-300., 0.);
        for v in [20, 40, 60, 87, 110, 127] {
            let a = note(&mut p, k, v, 0.31, false, None);
            let pair = (a.level(0.02, 0.30), a.centroid(0.02, 0.30));
            assert!(
                pair.0 > previous.0 && pair.1 > previous.1,
                "key {k} v{v}: {pair:?} after {previous:?}"
            );
            previous = pair;
        }
        if [36, 60, 81].contains(&k) {
            for v in [1, 18] {
                let span = previous.0 - note(&mut p, k, v, 0.31, false, None).level(0.02, 0.30);
                assert!((36.0..=40.).contains(&span), "key {k} span from {v}: {span}");
            }
        }
    }
}

#[test]
fn weinreich_two_stage_decay_and_low_ripple() {
    let mut p = piano(RATE);
    for k in [55, 60, 64, 67] {
        let key = p.scale[(k - 21) as usize];
        let a = note(&mut p, k, 68, 3.6, false, None);
        let (early, late, ripple) = decay(&a, &key);
        assert!(
            median(early) > median(late) && median(late) > 0.,
            "key {k}: early {early:?}, late {late:?}"
        );
        assert!(median(ripple) <= 1.2, "key {k} ripple {ripple:?}");
    }
}

#[test]
fn dry_resonance_halo_and_pedal_bloom() {
    let mut p = piano(RATE);
    for k in [33, 36, 43, 48, 55, 60, 67, 72] {
        let key = p.scale[(k - 21) as usize];
        let dry = note(&mut p, k, 68, 3., false, None);
        let wet = note(&mut p, k, 68, 3., true, Some(0.2));
        let (f, b) = fitted(&dry, &key);
        let off = halo(&dry, f, b);
        let bloom = halo(&wet, f, b) - off;
        let lift = wet.level(1., 3.) - dry.level(1., 3.);
        assert!(
            (-44.0..=-37.).contains(&off) && (8.0..=16.).contains(&bloom) && (1.0..=2.5).contains(&lift),
            "key {k}: dry halo {off}, halo lift {bloom}, sustained lift {lift} dB"
        );
    }
}

#[test]
fn stereo_decorrelation_and_player_perspective_lr() {
    let mut p = piano(RATE);
    // Include a bass, a tenor and a midrange string in the same take so
    // both the long-wavelength field and the upper partials carry signal.
    let events = [36, 48, 55, 60, 67, 72].map(|key| TimedEvent {
        offset: 0,
        event: PianoEvent::NoteOn { key, velocity: 68 },
    });
    let chord = probe::render(&mut p, 0.4, &events);
    let (_, corr) = chord.band_image(0.08, 0.35);
    assert!(corr[0] >= 0.75 && corr[1] >= 0.75, "bass coherence {corr:.2?}");
    assert!((0.35..=0.65).contains(&corr[2]), "lower middle coherence {corr:.2?}");
    for &c in &corr[3..] {
        assert!((-0.30..=0.35).contains(&c), "upper partial coherence {corr:.2?}");
    }
    for (key, span) in [(21, 2.5..=5.), (81, -4.5..=-2.), (93, -4.5..=-2.)] {
        let (_, lr) = note(&mut p, key, 68, 1., false, None).stereo();
        assert!(span.contains(&lr), "key {key} balance {lr:.2} dB");
    }
}

#[test]
fn felt_and_key_frame_separate_the_chord_attack_from_its_singing_tail() {
    let mut p = piano(RATE);
    let events = [60, 64, 67, 72].map(|key| TimedEvent {
        offset: 0,
        event: PianoEvent::NoteOn { key, velocity: 68 },
    });
    let chord = probe::render(&mut p, 1.8, &events);
    let (attack, _) = chord.band_image(0., 0.04);
    let (body, _) = chord.band_image(0.08, 0.35);
    let (tail, _) = chord.band_image(0.8, 1.8);
    assert!((-26.0..=-19.).contains(&attack[0]) && (-20.0..=-14.).contains(&attack[1]),
        "wooden attack below 200 Hz {attack:.1?}");
    assert!(attack[0] - body[0] >= 8. && attack[1] - body[1] >= 8.,
        "low attack and body shares {attack:.1?} {body:.1?}");
    assert!(body[5] < -40. && body[6] < -62., "mezzo forte upper bands {body:.1?}");
    assert!(tail[2] >= -2. && tail[5] <= -48., "mid-chord tail {tail:.1?}");
    for k in [60, 67, 72] {
        let key = p.scale[(k - 21) as usize];
        let a = note(&mut p, k, 68, 0.32, false, None);
        let (_, partials) = probe::voicing(&a, &key);
        let [fundamental, second, third, fourth] = partials;
        let lead = 10. * (fundamental / second.max(third).max(fourth)).log10();
        assert!(lead >= 9., "key {k} fundamental lead {lead:.1} dB");
    }
    let brightness = [28, 112].map(|v| {
        let a = note(&mut p, 60, v, 0.35, false, None);
        a.band_image(0.08, 0.35).0
    });
    for band in [5, 6] {
        let bloom = brightness[1][band] - brightness[0][band];
        assert!((10.0..=18.).contains(&bloom), "C4 band {band} soft to forte change {bloom:.1} dB");
    }
}

#[test]
fn gentle_frequency_selective_damper_release() {
    let mut p = piano(RATE);
    for k in [36, 60, 81] {
        let held = note(&mut p, k, 80, 0.8, false, None);
        let off = note(&mut p, k, 80, 0.8, false, Some(0.5));
        for (t, range) in [(0.6, -12.0..=-5.), (0.75, -34.0..=-22.)] {
            let drop = off.level(t - 0.01, t + 0.01) - held.level(t - 0.01, t + 0.01);
            assert!(range.contains(&drop), "key {k} release at {t}: {drop} dB");
        }
    }
}

#[test]
fn all_sound_off_click_free_fade() {
    let mut p = piano(RATE);
    let on = TimedEvent {
        offset: 0,
        event: PianoEvent::NoteOn {
            key: 60,
            velocity: 90,
        },
    };
    let reference = probe::render(&mut p, 0.035, &[on]);
    let start = 1024;
    let n = (RATE * 0.008) as usize;
    let stop = TimedEvent {
        offset: start as u32,
        event: PianoEvent::AllSoundOff,
    };
    let faded = probe::render(&mut p, 0.035, &[on, stop]);
    for (a, b) in [(&reference.l, &faded.l), (&reference.r, &faded.r)] {
        assert_eq!(&a[..start], &b[..start]);
        for j in 0..n {
            let w = (0.5 + 0.5 * (std::f64::consts::PI * (j + 1) as f64 / n as f64).cos()) as f32;
            assert_eq!(b[start + j], a[start + j] * w, "fade sample {j}");
        }
        assert!(b[start + n..].iter().all(|&x| x == 0.));
    }
    let next = TimedEvent {
        offset: stop.offset + 10,
        event: PianoEvent::NoteOn {
            key: 52,
            velocity: 80,
        },
    };
    let restarted = probe::render(&mut p, 0.05, &[on, stop, next]);
    assert_eq!(&restarted.l[..start + n], &faded.l[..start + n]);
    assert!(restarted.l[start + n..].iter().any(|x| x.abs() > 1e-4));
}

#[test]
fn pedalled_48_note_cpu_budget() {
    let mut p = ConcertPiano::new(RATE as f32);
    let cost = (0..3).map(|_| passage(&mut p)).fold(f64::INFINITY, f64::min);
    assert!(cost <= 0.08, "48-note pedalled render took {cost:.4} s/s");
}
