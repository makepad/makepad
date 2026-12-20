//! Willow Flute (*Pajupilli*, inspired by Jyrki Alakuijala's work) and Concert
//! Flute behaviour: continuous finger stopping, overtone selection and loudness
//! across a melody, attack level, top-register softening.

use std::f64::consts::TAU;

use makepad_phys_instruments::woodwind::{ConcertFlute, WillowFlute};
use makepad_phys_instruments::{midi_to_hz, PhysControl, PhysicalKind};

const FS: f64 = 48_000.0;
const BLOCK: usize = 256;

fn render(inst: &mut dyn makepad_phys_instruments::PhysInstrument, frames: usize) -> (Vec<f32>, Vec<f32>) {
    let (mut l, mut r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
    for (cl, cr) in l.chunks_mut(BLOCK).zip(r.chunks_mut(BLOCK)) {
        inst.render(cl, cr);
    }
    (l, r)
}

fn mono(l: &[f32], r: &[f32]) -> Vec<f64> {
    l.iter().zip(r).map(|(a, b)| 0.5 * f64::from(a + b)).collect()
}

fn rms_db(x: &[f64]) -> f64 {
    let p = x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64;
    10.0 * p.max(1e-20).log10()
}

fn tone_power(x: &[f64], hz: f64) -> f64 {
    let c = 2.0 * (TAU * hz / FS).cos();
    let len = x.len() as f64;
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for (i, &v) in x.iter().enumerate() {
        let w = 0.5 - 0.5 * (TAU * i as f64 / len).cos();
        let s0 = w * v + c * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - c * s1 * s2) / (len * len)
}

fn dominant(x: &[f64], base: f64, max: u32) -> u32 {
    (1..=max)
        .map(|h| (h, tone_power(x, base * f64::from(h))))
        .fold((0, 0.0), |a, b| if b.1 > a.1 { b } else { a })
        .0
}

type Flute = Box<dyn makepad_phys_instruments::PhysInstrument>;

fn willow() -> Flute {
    PhysicalKind::WillowFlute.build(FS as f32)
}

/// The peak over both channels.
fn peak(l: &[f32], r: &[f32]) -> f32 {
    l.iter().chain(r).fold(0.0f32, |a, v| a.max(v.abs()))
}

/// Sliding a finger over the end hole moves the bore continuously from open
/// to stopped: the tone never dies in between (an open and a closed end that
/// were cross-faded would cancel each other halfway).
#[test]
fn finger_closure_and_release_keep_the_tone_sounding() {
    let half = 0.5 * midi_to_hz(62);
    std::thread::scope(|scope| {
        let runs: Vec<_> = [0.30f32, 0.50, 0.68]
            .into_iter()
            .map(|breath| {
                scope.spawn(move || {
                    let mut f = willow();
                    f.control(PhysControl::Breath, breath);
                    f.note_on(62, 96);
                    let (l, r) = render(f.as_mut(), (0.5 * FS) as usize);
                    let open_db = rms_db(&mono(&l, &r)[(0.3 * FS) as usize..]);
                    let mut worst = f64::MAX;
                    let mut sounding = 0;
                    for closing in [true, false] {
                        for step in 0..60 {
                            let t = (step as f32 * 0.01 / 0.5).min(1.0);
                            f.control(PhysControl::Stopped, if closing { t } else { 1.0 - t });
                            let (l, r) = render(f.as_mut(), (0.01 * FS) as usize);
                            let m = mono(&l, &r);
                            worst = worst.min(rms_db(&m) - open_db);
                            sounding = dominant(&m, half, 14);
                        }
                    }
                    (breath, worst, sounding)
                })
            })
            .collect();
        for run in runs {
            let (breath, worst, sounding) = run.join().unwrap();
            assert!(worst > -15.0, "breath {breath}: finger stopping drops the tone by {:.1} dB", -worst);
            assert!(sounding > 0, "breath {breath}: no partial sounds after the finger moves");
        }
    });
}

/// The breath that makes the D4 tube speak each partial from rest (in halves of
/// the open pitch): a fresh note at each breath of a sweep, the centre of each
/// partial's range.
fn breath_map(stopped: bool) -> Vec<(u32, f32)> {
    let half = 0.5 * midi_to_hz(62);
    let mut hits: Vec<(u32, f32)> = Vec::new();
    for step in 0..25 {
        let breath = 0.04 + 0.04 * step as f32;
        let mut f = willow();
        f.control(PhysControl::Stopped, if stopped { 1.0 } else { 0.0 });
        f.control(PhysControl::Breath, breath);
        f.note_on(62, 96);
        let (l, r) = render(f.as_mut(), (0.34 * FS) as usize);
        let m = mono(&l, &r);
        let seg = &m[(0.16 * FS) as usize..];
        if tone_power(seg, half).sqrt() + (1..=14).map(|h| tone_power(seg, half * f64::from(h)).sqrt()).sum::<f64>() > 1e-4 {
            hits.push((dominant(seg, half, 14), breath));
        }
    }
    (1..=14)
        .filter_map(|h| {
            let b: Vec<f32> = hits.iter().filter(|(p, _)| *p == h).map(|(_, b)| *b).collect();
            (b.len() >= 2).then(|| (h, b[b.len() / 2]))
        })
        .collect()
}

/// An overtone tune on one tube, each note tongued at its breath with the
/// finger open on the even partials and closed on the odd ones: every note
/// speaks the partial asked for, from its first tenth of a second to its end,
/// and the notes sit within 7 dB of each other.
#[test]
fn willow_melody_speaks_every_natural_partial_within_seven_decibels() {
    let (open, stopped) = std::thread::scope(|scope| {
        let a = scope.spawn(|| breath_map(false));
        let b = scope.spawn(|| breath_map(true));
        (a.join().unwrap(), b.join().unwrap())
    });
    for h in [2, 4, 6, 8, 10, 12] {
        assert!(open.iter().any(|(p, _)| *p == h), "open tube never speaks {h}/2: {open:?}");
    }
    for h in [1, 3, 5, 7, 9] {
        assert!(stopped.iter().any(|(p, _)| *p == h), "stopped tube never speaks {h}/2: {stopped:?}");
    }
    let tune: [u32; 30] = [6, 8, 10, 8, 7, 6, 5, 4, 5, 6, 8, 10, 12, 10, 8, 7, 6, 8, 6, 5, 4, 3, 4, 6, 7, 8, 10, 8, 6, 8];
    let half = 0.5 * midi_to_hz(62);
    let mut f = willow();
    let (mut lo, mut hi) = (f64::MAX, f64::MIN);
    for (i, &h) in tune.iter().enumerate() {
        let is_stopped = h % 2 == 1;
        let map = if is_stopped { &stopped } else { &open };
        let &(got, breath) = map.iter().min_by_key(|(p, _)| p.abs_diff(h)).unwrap();
        f.control(PhysControl::Stopped, if is_stopped { 1.0 } else { 0.0 });
        f.control(PhysControl::Breath, breath);
        f.note_on(62, 96);
        let (l, r) = render(f.as_mut(), (0.52 * FS) as usize);
        let m = mono(&l, &r);
        let early = &m[(0.10 * FS) as usize..(0.22 * FS) as usize];
        let late = &m[(0.25 * FS) as usize..];
        assert_eq!(dominant(early, half, 14), got, "note {i} ({h}/2): wrong partial while the note settles");
        assert_eq!(dominant(late, half, 14), got, "note {i} ({h}/2): wrong partial held");
        let db = rms_db(late);
        lo = lo.min(db);
        hi = hi.max(db);
        f.note_off(62);
        render(f.as_mut(), (0.035 * FS) as usize);
    }
    assert!(hi - lo <= 7.0, "partial levels span {:.1} dB ({lo:.1}..{hi:.1})", hi - lo);
}

/// A tongued note starts without overshooting the level it settles to, so a
/// chord or a loud note stays clear of the output clipper.
#[test]
fn willow_attack_does_not_overshoot_its_settled_level() {
    let mut f = willow();
    for n in [76, 80, 83] {
        f.note_on(n, 96);
    }
    let (l, r) = render(f.as_mut(), (1.5 * FS) as usize);
    let (a, b) = ((0.1 * FS) as usize, (0.3 * FS) as usize);
    let attack = peak(&l[..a], &r[..a]);
    let settled = peak(&l[b..], &r[b..]);
    assert!(attack < 1.4 * settled, "attack peaks at {attack:.2}, settled {settled:.2}");
    assert!(attack < 0.85, "chord attack reaches {attack:.2}, into the output clipper");
}

/// The concert flute's top octave is softened and airier, not shrill: its
/// upper notes stay within 3 dB of the mid-register level.
#[test]
fn concert_flute_top_register_stays_level_with_the_middle() {
    let level = |note: u8| {
        let mut f = PhysicalKind::ConcertFlute.build(FS as f32);
        f.note_on(note, 80);
        let (l, r) = render(f.as_mut(), (1.0 * FS) as usize);
        rms_db(&mono(&l, &r)[(0.3 * FS) as usize..])
    };
    let mid = level(74);
    for note in [86, 88, 91] {
        let top = level(note);
        assert!((top - mid).abs() <= 3.0, "note {note} at {top:.1} dB against {mid:.1} dB mid-register");
    }
}

/// The level governor follows the player's dynamics and does not pump: a
/// louder note is louder, and a held note keeps one level.
#[test]
fn willow_level_follows_dynamics_and_holds_steady() {
    let held = |vel: u8| {
        let mut f = willow();
        f.note_on(76, vel);
        let (l, r) = render(f.as_mut(), (1.4 * FS) as usize);
        let m = mono(&l, &r);
        let win = (0.1 * FS) as usize;
        let levels: Vec<f64> = (3..14).map(|k| rms_db(&m[k * win..(k + 1) * win])).collect();
        let (lo, hi) = levels.iter().fold((f64::MAX, f64::MIN), |(a, b), &x| (a.min(x), b.max(x)));
        (levels.iter().sum::<f64>() / levels.len() as f64, hi - lo)
    };
    let (soft, soft_wobble) = held(40);
    let (loud, loud_wobble) = held(110);
    assert!(loud - soft >= 6.0, "key velocity 40 to 110 changes the level by only {:.1} dB", loud - soft);
    assert!(soft_wobble <= 2.0 && loud_wobble <= 2.0, "held notes pump by {soft_wobble:.1} / {loud_wobble:.1} dB");
}

// ---- v3 measurement helpers ----

fn fft_power(x: &[f64]) -> Vec<f64> {
    let n = x.len().next_power_of_two() / if x.len().is_power_of_two() { 1 } else { 2 };
    let mut re: Vec<f64> = (0..n).map(|i| x[i] * (0.5 - 0.5 * (TAU * i as f64 / n as f64).cos())).collect();
    let mut im = vec![0.0f64; n];
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -TAU / len as f64;
        for s in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (wr, wi) = ((ang * k as f64).cos(), (ang * k as f64).sin());
                let (a, b) = (s + k, s + k + len / 2);
                let (tr, ti) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len <<= 1;
    }
    (0..n / 2).map(|i| re[i] * re[i] + im[i] * im[i]).collect()
}

/// Energy between the harmonics against the harmonic energy, in dB, over 1-8 kHz.
fn inter_harmonic_db(x: &[f64], f0: f64) -> f64 {
    let p = fft_power(x);
    let n = 2 * p.len();
    let bin_hz = FS / n as f64;
    let (mut harm, mut inter) = (0.0, 0.0);
    for (i, &v) in p.iter().enumerate() {
        let hz = i as f64 * bin_hz;
        if !(1000.0..=8000.0).contains(&hz) {
            continue;
        }
        let r = hz / f0;
        if (r - r.round()).abs() * f0 < 0.12 * f0 {
            harm += v;
        } else {
            inter += v;
        }
    }
    10.0 * (inter / harm.max(1e-30)).max(1e-30).log10()
}

/// Share of the total power above `hz`, in dB.
fn share_above_db(x: &[f64], hz: f64) -> f64 {
    let p = fft_power(x);
    let bin_hz = FS / (2 * p.len()) as f64;
    let tot: f64 = p.iter().sum();
    let hi: f64 = p.iter().enumerate().filter(|(i, _)| *i as f64 * bin_hz > hz).map(|(_, v)| v).sum();
    10.0 * (hi / tot.max(1e-30)).max(1e-30).log10()
}

/// Mean over harmonics `1..=6` of the dB standard deviation across 50 ms frames of 0.5..2 s.
fn harmonic_wobble_db(x: &[f64], f0: f64) -> f64 {
    let frame = (0.05 * FS) as usize;
    let first = (0.5 * FS) as usize / frame;
    let frames = x.len() / frame;
    let mut total = 0.0;
    for h in 1..=6u32 {
        let db: Vec<f64> = (first..frames)
            .map(|k| 10.0 * tone_power(&x[k * frame..(k + 1) * frame], f0 * f64::from(h)).max(1e-30).log10())
            .collect();
        let mean = db.iter().sum::<f64>() / db.len() as f64;
        total += (db.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / db.len() as f64).sqrt();
    }
    total / 6.0
}

/// Pitch of `f0`'s partial in each 100 ms frame from 0.4 s, in cents from nominal.
fn pitch_track_cents(x: &[f64], f0: f64) -> Vec<f64> {
    let frame = (0.1 * FS) as usize;
    (4..x.len() / frame)
        .map(|k| {
            let seg = &x[k * frame..(k + 1) * frame];
            (-30..=30)
                .map(|c| (c as f64, tone_power(seg, f0 * (c as f64 / 1200.0).exp2())))
                .fold((0.0, 0.0), |a, b| if b.1 > a.1 { b } else { a })
                .0
        })
        .collect()
}

/// The willow tune played as the audition plays it (each note tongued on the
/// sounding tube with its breath and finger set at the same instant): the worst
/// attack overshoot beyond both neighbouring notes' levels in dB, the worst
/// thump below 150 Hz in the first 30 ms against the note's level in dB, and
/// the spread of the notes' levels in dB.
fn willow_tune_stats() -> (f64, f64, f64) {
    let (open, stopped) = std::thread::scope(|scope| {
        let a = scope.spawn(|| breath_map(false));
        let b = scope.spawn(|| breath_map(true));
        (a.join().unwrap(), b.join().unwrap())
    });
    let tune: [(u32, f64); 30] = [
        (6, 1.0), (8, 1.0), (10, 1.0), (8, 0.5), (7, 0.5), (6, 1.0), (5, 1.0), (4, 2.0), (5, 0.5), (6, 0.5),
        (8, 1.0), (10, 1.0), (12, 1.0), (10, 1.5), (8, 0.5), (7, 1.0), (6, 1.0), (8, 1.0), (6, 1.0), (5, 1.0),
        (4, 1.0), (3, 1.0), (4, 1.0), (6, 2.0), (7, 0.5), (8, 0.5), (10, 1.0), (8, 1.0), (6, 1.0), (8, 3.0),
    ];
    let beat = 60.0 / 104.0;
    let mut f = willow();
    let (mut lo, mut hi) = (f64::MAX, f64::MIN);
    let (mut worst_over, mut worst_lf) = (f64::MIN, f64::MIN);
    let mut prev_db = f64::MIN;
    for &(h, beats) in &tune {
        let is_stopped = h % 2 == 1;
        let map = if is_stopped { &stopped } else { &open };
        let &(_, breath) = map.iter().min_by_key(|(p, _)| p.abs_diff(h)).unwrap();
        f.control(PhysControl::Stopped, if is_stopped { 1.0 } else { 0.0 });
        f.control(PhysControl::Breath, breath);
        f.note_on(62, 96);
        let (l, r) = render(f.as_mut(), ((beats * beat - 0.035) * FS) as usize);
        let m = mono(&l, &r);
        f.note_off(62);
        render(f.as_mut(), (0.035 * FS) as usize);
        let level = rms_db(&m[m.len() / 2..]);
        let frame = (0.005 * FS) as usize;
        let peak = (0..(0.1 * FS) as usize / frame)
            .map(|k| rms_db(&m[k * frame..(k + 1) * frame]))
            .fold(f64::MIN, f64::max);
        worst_over = worst_over.max(peak - level.max(prev_db));
        prev_db = level;
        let head = &m[..(0.03 * FS) as usize];
        let thump: f64 = (2..=14).map(|k| tone_power(head, 10.0 * k as f64)).sum();
        worst_lf = worst_lf.max(10.0 * thump.max(1e-30).log10() - level);
        lo = lo.min(level);
        hi = hi.max(level);
    }
    (worst_over, worst_lf, hi - lo)
}

/// Changing partial between tongued notes does not plop: the new note's attack
/// stays near its settled level (the level governor holds the burst a loud
/// partial makes), the finger's closing and opening leave no low-frequency
/// thump, and the notes keep a tight level spread.
#[test]
fn v3_willow_partial_changes_have_no_plop() {
    let (over, thump, spread) = willow_tune_stats();
    assert!(over <= 5.5, "an attack overshoots its neighbours by {over:.1} dB");
    assert!(thump <= -45.0, "a note change thumps at {thump:.1} dB below 150 Hz");
    assert!(spread <= 4.5, "the notes span {spread:.1} dB");
}

/// The first `len` samples (a power of two) of a held note from 0.5 s on.
fn held_segment(m: &[f64], len: usize) -> &[f64] {
    &m[(0.5 * FS) as usize..(0.5 * FS) as usize + len]
}

fn held_concert(note: u8, vel: u8) -> Vec<f64> {
    let mut f = PhysicalKind::ConcertFlute.build(FS as f32);
    f.note_on(note, vel);
    let (l, r) = render(f.as_mut(), (2.0 * FS) as usize);
    mono(&l, &r)
}

/// A held flute note carries breath between its harmonics all through the
/// sustain, not only at the attack, in the middle of the compass and at the
/// top, at soft and normal dynamics (v2: -49 and -57 dB at G5 and D6).
#[test]
fn v3_flute_sustain_carries_breath_between_harmonics() {
    for (note, vel) in [(79u8, 80u8), (79, 40), (86, 80)] {
        let m = held_concert(note, vel);
        let inter = inter_harmonic_db(held_segment(&m, 32768), midi_to_hz(note));
        assert!(inter > -40.0, "note {note} v{vel}: only {inter:.1} dB of breath between the harmonics");
    }
}

/// A held note keeps moving (breath, embouchure and vibrato change its
/// harmonic balance) and stays in tune (v2 wobble 0.1-0.2 dB).
#[test]
fn v3_flute_sustain_keeps_moving_in_tune() {
    for note in [74u8, 79, 86] {
        let m = held_concert(note, 80);
        let f0 = midi_to_hz(note);
        let wobble = harmonic_wobble_db(&m, f0);
        assert!(wobble >= 0.4, "note {note}: harmonics move by only {wobble:.2} dB");
        let track = pitch_track_cents(&m, f0);
        let mean = track.iter().sum::<f64>() / track.len() as f64;
        assert!(mean.abs() <= 3.0, "note {note}: sustain sits {mean:.1} cents off pitch");
        assert!(
            track.iter().all(|c| (c - mean).abs() <= 6.0),
            "note {note}: pitch wanders {track:?} cents"
        );
    }
}

/// The concert flute's top register is airy rather than a bright pure whistle:
/// little energy above 4 kHz on D6 and G6 (v2: -22 and -20 dB of the total),
/// without dulling the middle register (G5 stays at -28 dB).
#[test]
fn v3_concert_flute_top_is_soft_and_the_middle_is_not_dulled() {
    for note in [86u8, 91] {
        let share = share_above_db(held_segment(&held_concert(note, 80), 32768), 4000.0);
        assert!(share <= -26.0, "note {note}: {share:.1} dB of its power sits above 4 kHz");
    }
    let mid = share_above_db(held_segment(&held_concert(79, 80), 32768), 4000.0);
    assert!(mid >= -34.0, "G5 dulled to {mid:.1} dB above 4 kHz");
}

/// A variation is an individual instrument: variation 0 is the reference, any
/// other seed plays a different breath with the same tuning and loudness.
#[test]
fn v3_flutes_with_variation_are_individuals_in_tune() {
    let make: [(&str, fn(u64) -> Flute); 2] = [
        ("concert", |v| Box::new(ConcertFlute::with_variation(FS as f32, v))),
        ("willow", |v| Box::new(WillowFlute::with_variation(FS as f32, v))),
    ];
    for (name, make) in make {
        let play = |v: u64| {
            let mut f = make(v);
            f.note_on(74, 80);
            let (l, r) = render(f.as_mut(), (1.5 * FS) as usize);
            mono(&l, &r)
        };
        let reference = play(0);
        let kind = if name == "concert" { PhysicalKind::ConcertFlute } else { PhysicalKind::WillowFlute };
        let mut built = kind.build(FS as f32);
        built.note_on(74, 80);
        let (l, r) = render(built.as_mut(), (1.5 * FS) as usize);
        assert_eq!(mono(&l, &r), reference, "{name}: variation 0 is the reference instrument");
        let level = rms_db(&reference[(0.3 * FS) as usize..]);
        let pitch = |m: &[f64]| {
            let t = pitch_track_cents(m, midi_to_hz(74));
            t.iter().sum::<f64>() / t.len() as f64
        };
        let ref_pitch = pitch(&reference);
        for v in 1..=3u64 {
            let m = play(v);
            assert_ne!(m, reference, "{name} variation {v} is a clone");
            let db = rms_db(&m[(0.3 * FS) as usize..]);
            assert!((db - level).abs() <= 1.5, "{name} variation {v}: level {db:.1} against {level:.1} dB");
            assert!((pitch(&m) - ref_pitch).abs() <= 0.5, "{name} variation {v}: tuning moved");
        }
    }
}
