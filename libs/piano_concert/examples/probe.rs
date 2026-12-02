//! Rendered acoustic measurements, using stereo power for levels and spectra.
//! Run the probe in release for construction and render timing. An optional
//! directory argument also writes chromatic, velocity and arpeggio float WAVs.
//! The high-band columns give the 4–16 kHz share of attack energy and the
//! 8–16 kHz level relative to 4–8 kHz, in dB. Other levels use dBFS.
use makepad_piano_concert::{ConcertConfig, ConcertPiano, PianoEvent, TimedEvent};
use std::time::Instant;

pub(crate) const RATE: f64 = 48000.;
pub(crate) fn piano(rate: f64) -> ConcertPiano {
    ConcertPiano::with_config(
        rate as f32,
        &ConcertConfig {
            room_mix: 0.,
            ..Default::default()
        },
    )
}
pub(crate) struct Audio {
    pub l: Vec<f32>,
    pub r: Vec<f32>,
    rate: f64,
}
impl Audio {
    fn window(&self, a: f64, b: f64) -> (&[f32], &[f32]) {
        let start = (a * self.rate).round() as usize;
        let end = (b * self.rate).round() as usize;
        (&self.l[start..end], &self.r[start..end])
    }
    fn spec(&self, a: f64, b: f64) -> (f64, Vec<f64>) {
        let (l, r) = self.window(a, b);
        spectrum(l, r, self.rate)
    }
    pub fn level(&self, a: f64, b: f64) -> f64 {
        let (l, r) = self.window(a, b);
        db(energy(l, r) / l.len() as f64)
    }
    pub fn centroid(&self, a: f64, b: f64) -> f64 {
        let (hz, s) = self.spec(a, b);
        s.iter().enumerate().map(|(i, p)| p * i as f64 * hz).sum::<f64>() / s.iter().sum::<f64>()
    }
    #[cfg(test)]
    pub(crate) fn band_image(&self, a: f64, b: f64) -> ([f64; 7], [f64; 7]) {
        let (l, r) = self.window(a, b);
        let sum: Vec<_> = l.iter().zip(r).map(|(x, y)| x + y).collect();
        let left = spectrum(l, l, self.rate);
        let right = spectrum(r, r, self.rate);
        let both = spectrum(&sum, &sum, self.rate);
        let edges = [27., 80., 200., 500., 1200., 2800., 6000., 12000.];
        let mut power = [0.; 7];
        let mut corr = [0.; 7];
        for i in 0..7 {
            let integrate = |s| band(s, edges[i], edges[i + 1]);
            let (ll, rr) = (integrate(&left), integrate(&right));
            power[i] = ll + rr;
            corr[i] = (integrate(&both) - power[i]) / (2. * (ll * rr).sqrt());
        }
        let total: f64 = power.iter().sum();
        (power.map(|x| db(x / total)), corr)
    }
    pub fn stereo(&self) -> (f64, f64) {
        let (l, r) = self.window(0.1, 1.);
        let mut ll = 0.;
        let mut rr = 0.;
        let mut lr = 0.;
        for (&a, &b) in l.iter().zip(r) {
            let (a, b) = (a as f64, b as f64);
            ll += a * a;
            rr += b * b;
            lr += a * b;
        }
        (lr / (ll * rr).sqrt(), db(ll / rr))
    }
}
pub(crate) fn render(p: &mut ConcertPiano, seconds: f64, events: &[TimedEvent]) -> Audio {
    p.reset();
    let rate = p.sample_rate() as f64;
    let n = (rate * seconds).round() as usize;
    let (mut l, mut r) = (vec![0.; n], vec![0.; n]);
    p.process(events, &mut l, &mut r);
    Audio { l, r, rate }
}
pub(crate) fn note(p: &mut ConcertPiano, k: u8, v: u8, seconds: f64, pedal: bool, off: Option<f64>) -> Audio {
    let mut ev = vec![
        TimedEvent {
            offset: 0,
            event: PianoEvent::Sustain {
                value: if pedal { 1. } else { 0. },
            },
        },
        TimedEvent {
            offset: 0,
            event: PianoEvent::NoteOn { key: k, velocity: v },
        },
    ];
    if let Some(t) = off {
        ev.push(TimedEvent {
            offset: (t * p.sample_rate() as f64).round() as u32,
            event: PianoEvent::NoteOff { key: k },
        });
    }
    render(p, seconds, &ev)
}
fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0usize;
    for i in 0..n {
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
        let mut m = n >> 1;
        while m >= 1 && j & m != 0 {
            j ^= m;
            m >>= 1;
        }
        j |= m;
    }
    let mut len = 2;
    while len <= n {
        let ang = -std::f64::consts::TAU / len as f64;
        let (wr, wi) = (ang.cos(), ang.sin());
        let mut i = 0;
        while i < n {
            let (mut cr, mut ci) = (1.0f64, 0.0f64);
            for k in 0..len / 2 {
                let (ar, ai) = (re[i + k], im[i + k]);
                let (br, bi) = (re[i + k + len / 2], im[i + k + len / 2]);
                let (tr, ti) = (br * cr - bi * ci, br * ci + bi * cr);
                re[i + k] = ar + tr;
                im[i + k] = ai + ti;
                re[i + k + len / 2] = ar - tr;
                im[i + k + len / 2] = ai - ti;
                let ncr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = ncr;
            }
            i += len;
        }
        len <<= 1;
    }
}

/// Mean of the two channels' one-sided power spectra (periodic Hann), as
/// used throughout the acoustic measurements.
fn spectrum(l: &[f32], r: &[f32], rate: f64) -> (f64, Vec<f64>) {
    let n = l.len().max(2).next_power_of_two();
    let w: Vec<f64> = (0..l.len())
        .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / l.len() as f64).cos())
        .collect();
    let norm = n as f64 * w.iter().map(|x| x * x).sum::<f64>().max(1e-30);
    let mut power = vec![0.0; n / 2 + 1];
    for ch in [l, r] {
        let (mut re, mut im) = (vec![0.0; n], vec![0.0; n]);
        for (i, &v) in ch.iter().enumerate() {
            re[i] = v as f64 * w[i];
        }
        fft(&mut re, &mut im);
        for k in 0..=n / 2 {
            let one = if k == 0 || k == n / 2 { 1.0 } else { 2.0 };
            power[k] += 0.5 * one * (re[k] * re[k] + im[k] * im[k]) / norm;
        }
    }
    (rate / n as f64, power)
}

fn band(s: &(f64, Vec<f64>), lo: f64, hi: f64) -> f64 {
    let a = ((lo / s.0).ceil().max(0.0)) as usize;
    let b = ((hi / s.0).ceil() as usize).min(s.1.len());
    if a >= b {
        0.0
    } else {
        s.1[a..b].iter().sum()
    }
}

/// Stereo band powers and powers of the first four stretched partials,
/// from the settled attack of a single dry note. Sum powers before taking
/// logarithms so that quieter keys retain their weight in a passage.
pub(crate) fn voicing(a: &Audio, key: &makepad_piano_concert::scale::KeyScale) -> ([f64; 7], [f64; 4]) {
    let s = a.spec(0.02, 0.32);
    let edges = [20., 80., 200., 500., 1200., 2800., 6000., 12000.];
    let bands = std::array::from_fn(|i| band(&s, edges[i], edges[i + 1]));
    let partials = std::array::from_fn(|i| {
        let hz = key.partial(i + 1);
        band(&s, hz - 10., hz + 10.)
    });
    (bands, partials)
}

fn db(x: f64) -> f64 {
    10.0 * x.max(1e-30).log10()
}

fn energy(l: &[f32], r: &[f32]) -> f64 {
    l.iter()
        .zip(r)
        .map(|(&a, &b)| 0.5 * ((a as f64).powi(2) + (b as f64).powi(2)))
        .sum()
}

fn peak(s: &(f64, Vec<f64>), f: f64, half: f64) -> (f64, f64) {
    let lo = ((f - half) / s.0).round().max(1.) as usize;
    let hi = (((f + half) / s.0).round() as usize).min(s.1.len() - 2);
    let Some(i) = (lo..=hi).max_by(|&a, &b| s.1[a].total_cmp(&s.1[b])) else {
        return (f, 0.);
    };
    let (a, b, c) = (db(s.1[i - 1]), db(s.1[i]), db(s.1[i + 1]));
    let delta = (0.5 * (a - c) / (a - 2. * b + c).min(-1e-12)).clamp(-0.5, 0.5);
    ((i as f64 + delta) * s.0, s.1[i])
}
fn regression(x: &[f64], y: &[f64]) -> (f64, f64, f64) {
    let n = x.len() as f64;
    let mean = x.iter().sum::<f64>() / n;
    let level = y.iter().sum::<f64>() / n;
    let slope = x
        .iter()
        .zip(y)
        .map(|(&t, &v)| (t - mean) * (v - level))
        .sum::<f64>()
        / x.iter().map(|&t| (t - mean).powi(2)).sum::<f64>();
    let error = x
        .iter()
        .zip(y)
        .map(|(&t, &v)| (v - level - slope * (t - mean)).powi(2))
        .sum::<f64>()
        / n;
    (level - mean * slope, slope, error)
}
pub(crate) fn fitted(a: &Audio, design: &makepad_piano_concert::scale::KeyScale) -> (f64, f64) {
    let s = a.spec(0.08, 1.08);
    let floor = s.1.iter().copied().fold(0., f64::max) * 1e-6;
    let (mut x, mut y) = (Vec::new(), Vec::new());
    for n in 1..=28 {
        let hz = design.partial(n);
        if hz > 12000. {
            break;
        }
        let (f, amplitude) = peak(&s, hz, (design.fundamental * 0.18).min(10.));
        if amplitude > floor {
            x.push((n * n) as f64);
            y.push((f / n as f64).powi(2));
        }
    }
    let (c, k, _) = regression(&x, &y);
    (c.sqrt(), k / c)
}
pub(crate) fn halo(a: &Audio, f0: f64, b: f64) -> f64 {
    let s = a.spec(0.3, 1.3);
    let half = (0.3 * f0).min(12.);
    let total = band(&s, 20., 12000.);
    let mut series = 0.;
    for n in 1..=440 {
        let n = n as f64;
        let f = n * f0 * (1. + b * n * n).sqrt();
        if f >= 12000. {
            break;
        }
        series += band(&s, (f - half).max(20.), (f + half).min(12000.));
    }
    db(((total - series) / total).max(1e-12))
}
pub(crate) fn decay(
    a: &Audio,
    key: &makepad_piano_concert::scale::KeyScale,
) -> ([f64; 8], [f64; 8], [f64; 8]) {
    let t: Vec<_> = (0..=34).map(|i| 0.1 + 0.095 * i as f64).collect();
    let mut levels: [Vec<f64>; 8] = std::array::from_fn(|_| Vec::new());
    for &time in &t {
        let s = a.spec(time, time + 0.2);
        for (i, v) in levels.iter_mut().enumerate() {
            let f = key.partial(i + 1);
            let half = (0.3 * key.fundamental).min(12.);
            v.push(db(band(&s, f - half, f + half)));
        }
    }
    let early = t.partition_point(|&x| x <= 1.);
    let late = t.partition_point(|&x| x < 1.5);
    let mid = t.partition_point(|&x| x <= 2.);
    let slopes = |start: usize, end: usize| {
        std::array::from_fn(|i| -regression(&t[start..end], &levels[i][start..end]).1)
    };
    let ripple = std::array::from_fn(|i| {
        let residual = |a: usize, b: usize| regression(&t[a..b], &levels[i][a..b]).2 * (b - a) as f64;
        ((residual(0, mid / 2) + residual(mid / 2, mid)) / mid as f64).sqrt()
    });
    (slopes(0, early), slopes(late, t.len()), ripple)
}
pub(crate) fn median(mut x: [f64; 8]) -> f64 {
    x.sort_by(f64::total_cmp);
    0.5 * (x[3] + x[4])
}
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn thread_seconds() -> Option<f64> {
    #[repr(C)]
    struct Timespec {
        seconds: std::ffi::c_long,
        nanoseconds: std::ffi::c_long,
    }
    extern "C" {
        fn clock_gettime(id: i32, out: *mut Timespec) -> i32;
    }
    #[cfg(target_os = "macos")]
    const THREAD_CLOCK: i32 = 16;
    #[cfg(target_os = "linux")]
    const THREAD_CLOCK: i32 = 3;
    let mut stamp = Timespec {
        seconds: 0,
        nanoseconds: 0,
    };
    // The operating system only writes the supplied timespec.
    (unsafe { clock_gettime(THREAD_CLOCK, &mut stamp) } == 0)
        .then(|| stamp.seconds as f64 + stamp.nanoseconds as f64 * 1e-9)
}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn thread_seconds() -> Option<f64> {
    None
}
pub(crate) fn passage(p: &mut ConcertPiano) -> f64 {
    let mut ev = vec![TimedEvent {
        offset: 0,
        event: PianoEvent::Sustain { value: 1. },
    }];
    let rate = p.sample_rate();
    for i in 0..48 {
        ev.push(TimedEvent {
            offset: (rate * 0.125 * i as f32) as u32,
            event: PianoEvent::NoteOn {
                key: 24 + (i * 29 % 72) as u8,
                velocity: 60 + (i * 13 % 50) as u8,
            },
        });
    }
    p.reset();
    let len = (rate * 10.) as usize;
    let (mut l, mut r) = (vec![0.; len], vec![0.; len]);
    let start = Instant::now();
    let cpu = thread_seconds();
    p.process(&ev, &mut l, &mut r);
    let elapsed = cpu
        .zip(thread_seconds())
        .map_or_else(|| start.elapsed().as_secs_f64(), |(start, end)| end - start);
    std::hint::black_box((l, r));
    elapsed / 10.
}

/// A windowed-sinc interpolator preserves the 16 kHz measurement band on
/// the same physical frequency grid at every source rate.
fn rate_spectrum(a: &Audio) -> (f64, Vec<f64>) {
    let frame = |source: &[f32]| {
        let start = (0.02 * RATE) as usize;
        let end = (0.30 * RATE) as usize;
        if a.rate == RATE {
            return source[start..end].to_vec();
        }
        let cutoff = 0.46 * RATE.min(a.rate) / a.rate;
        let radius = (40. * a.rate / RATE).ceil() as i32;
        // The three requested ratios repeat their fractional phases in at
        // most 160 output samples; build each phase's filter just once.
        let phases = 160;
        let weights: Vec<_> = (0..phases)
            .map(|p| {
                let frac = p as f64 / phases as f64;
                let mut taps: Vec<_> = (-radius..=radius)
                    .map(|i| {
                        let d = i as f64 - frac;
                        let angle = std::f64::consts::TAU * cutoff * d;
                        let win =
                            (0.5 + 0.5 * (std::f64::consts::PI * d / (radius as f64 + 1.)).cos()).powi(2);
                        2. * cutoff
                            * win
                            * if angle.abs() < 1e-12 {
                                1.
                            } else {
                                angle.sin() / angle
                            }
                    })
                    .collect();
                let norm = taps.iter().sum::<f64>();
                for w in &mut taps {
                    *w /= norm;
                }
                taps
            })
            .collect();
        (start..end)
            .map(|j| {
                let phase = (j as f64 * a.rate / RATE * phases as f64).round() as usize;
                let at = phase / phases - radius as usize;
                weights[phase % phases]
                    .iter()
                    .zip(&source[at..])
                    .map(|(w, x)| w * (*x as f64))
                    .sum::<f64>() as f32
            })
            .collect()
    };
    spectrum(&frame(&a.l), &frame(&a.r), RATE)
}

pub(crate) fn compare_rates(
    reference: &Audio,
    host: &Audio,
    key: &makepad_piano_concert::scale::KeyScale,
) -> ([(f64, f64); 4], f64) {
    let a = rate_spectrum(reference);
    let b = rate_spectrum(host);
    // Measure the same resolved partial in both recordings. Two nearly
    // equal harmonics can swap rank while retaining their individual pitch.
    let half = (0.2 * key.fundamental).min(20.);
    let mut strongest = (0., 0., 0.);
    for n in 1..=8 {
        let f = key.partial(n);
        if f > 14000. {
            break;
        }
        let (measured, power) = peak(&a, f, half);
        if power > strongest.2 {
            strongest = (f, measured, power);
        }
    }
    let bands = [(20., 500.), (500., 2000.), (2000., 8000.), (8000., 16000.)];
    let (host_pitch, _) = peak(&b, strongest.0, half);
    let cents = 1200. * (strongest.1 / host_pitch).log2().abs();
    (bands.map(|(lo, hi)| (db(band(&a, lo, hi)), db(band(&b, lo, hi)))), cents)
}

#[cfg(not(test))]
fn wav(path: &std::path::Path, a: &Audio) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let size = (a.l.len() * 8) as u32;
    let rate = a.rate as u32;
    f.write_all(b"RIFF")?;
    f.write_all(&(size + 36).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&3u16.to_le_bytes())?;
    f.write_all(&2u16.to_le_bytes())?;
    for n in [rate, rate * 8] {
        f.write_all(&n.to_le_bytes())?;
    }
    f.write_all(&8u16.to_le_bytes())?;
    f.write_all(&32u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&size.to_le_bytes())?;
    for (l, r) in a.l.iter().zip(&a.r) {
        f.write_all(&l.to_le_bytes())?;
        f.write_all(&r.to_le_bytes())?;
    }
    f.flush()
}
#[cfg(not(test))]
fn renders(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for (label, mix) in [("dry", 0.), ("wet", 0.14)] {
        let mut p = ConcertPiano::with_config(
            RATE as f32,
            &ConcertConfig {
                room_mix: mix,
                ..Default::default()
            },
        );
        for name in ["chromatic", "velocity", "arpeggio"] {
            let mut events = Vec::new();
            if name == "arpeggio" {
                events.push(TimedEvent {
                    offset: 0,
                    event: PianoEvent::Sustain { value: 1. },
                });
            }
            let notes: Vec<(u8, u8)> = match name {
                "chromatic" => (21..=108).map(|k| (k, 68)).collect(),
                "velocity" => [36, 60, 81]
                    .into_iter()
                    .flat_map(|k| [1, 18, 38, 60, 82, 105, 127].map(|v| (k, v)))
                    .collect(),
                _ => [
                    45, 52, 60, 64, 71, 76, 71, 64, 41, 48, 57, 60, 64, 69, 76, 72, 43, 50, 59, 62, 69, 74,
                    79, 74, 36, 48, 55, 64, 67, 72, 76, 84,
                ]
                .into_iter()
                .enumerate()
                .map(|(i, k)| (k, 56 + (i * 13 % 39) as u8))
                .collect(),
            };
            let step = if name == "velocity" { 0.70 } else { 0.14 };
            for (i, &(key, velocity)) in notes.iter().enumerate() {
                events.push(TimedEvent {
                    offset: (RATE * i as f64 * step) as u32,
                    event: PianoEvent::NoteOn { key, velocity },
                });
                events.push(TimedEvent {
                    offset: (RATE * (i as f64 + 0.88) * step) as u32,
                    event: PianoEvent::NoteOff { key },
                });
            }
            let end = notes.len() as f64 * step;
            events.push(TimedEvent {
                offset: ((end + 0.5) * RATE) as u32,
                event: PianoEvent::Sustain { value: 0. },
            });
            wav(
                &dir.join(format!("{name}-{label}.wav")),
                &render(&mut p, end + 2., &events),
            )?;
        }
    }
    Ok(())
}
#[cfg(not(test))]
fn main() -> std::io::Result<()> {
    let start = Instant::now();
    let mut p = piano(RATE);
    println!("construction_ms {:.3}", 1000. * start.elapsed().as_secs_f64());
    for k in 21..=108 {
        let key = p.scale()[(k - 21) as usize];
        let (bands, partials) = voicing(&note(&mut p, k, 72, 0.32, false, None), &key);
        let total = bands.iter().sum::<f64>();
        println!("voicing {k} v72 band_share_dB {:.2?} partial_dBFS {:.2?}",
            bands.map(|power| db(power / total)), partials.map(db));
    }
    for k in 21..=93 {
        let key = p.scale()[(k - 21) as usize];
        let decay_key = [21, 24, 28, 33, 36].contains(&k) || (55..=67).contains(&k);
        let resonance_key = (33..=72).contains(&k);
        let duration = if decay_key {
            3.6
        } else if resonance_key {
            3.0
        } else {
            1.1
        };
        let dry = note(&mut p, k, 68, duration, false, None);
        let (corr, balance) = dry.stereo();
        println!("stereo {k} corr {corr:.4} LR {balance:.2}");
        if resonance_key || decay_key {
            let (f, b) = fitted(&dry, &key);
            if decay_key {
                let (early, late, ripple) = decay(&dry, &key);
                println!("decay {k} B {b:.6e} early {early:.1?} late {late:.1?} early_median {:.2} late_median {:.2} ripple {:.3}",median(early),median(late),median(ripple));
            }
            if resonance_key {
                let off = halo(&dry, f, b);
                let pedal = note(&mut p, k, 68, 3., true, Some(0.2));
                println!(
                    "resonance {k} dry {off:.2} pedal_delta {:.2} energy_delta {:.2}",
                    halo(&pedal, f, b) - off,
                    pedal.level(1., 3.) - dry.level(1., 3.)
                );
            }
        }
    }
    let mut linear = ConcertPiano::with_config(
        RATE as f32,
        &ConcertConfig {
            room_mix: 0.,
            phantoms: 0.,
            ..Default::default()
        },
    );
    for k in [21, 24, 28, 33, 36] {
        let shares = [28, 112].map(|v| {
            let a = note(&mut p, k, v, 1.3, false, None);
            let z = note(&mut linear, k, v, 1.3, false, None);
            let numerator = a
                .l
                .iter()
                .zip(&z.l)
                .zip(a.r.iter().zip(&z.r))
                .map(|((&a, &l), (&b, &r))| 0.5 * ((a - l) as f64).powi(2) + 0.5 * ((b - r) as f64).powi(2))
                .sum::<f64>();
            db(numerator / energy(&a.l, &a.r))
        });
        println!(
            "phantom {k} pp {:.2} ff {:.2} growth {:.2}",
            shares[0],
            shares[1],
            shares[1] - shares[0]
        );
    }
    for k in 66..=96 {
        let a = note(&mut p, k, 100, 0.35, false, None);
        let s = a.spec(0.005, 0.10);
        let total = band(&s, 20., 16000.);
        let lower = band(&s, 4000., 8000.);
        let upper = band(&s, 8000., 16000.);
        println!(
            "high_band {k} share {:.2} octave_delta {:.2}",
            db((upper + lower) / total),
            db(upper / lower)
        );
    }
    for k in [21, 24, 36, 48, 60, 72, 81, 84, 96, 108] {
        let levels = [1, 18, 127].map(|v| note(&mut p, k, v, 0.31, false, None).level(0.02, 0.30));
        let centroids =
            [20, 40, 60, 87, 110, 127].map(|v| note(&mut p, k, v, 0.31, false, None).centroid(0.02, 0.30));
        println!(
            "velocity {k} span1 {:.2} span18 {:.2} centroids {centroids:.1?}",
            levels[2] - levels[0],
            levels[2] - levels[1]
        );
    }
    for k in [36, 60, 81] {
        let a = note(&mut p, k, 80, 0.8, false, None);
        let d = note(&mut p, k, 80, 0.8, false, Some(0.5));
        println!(
            "release {k} {:.2} {:.2}",
            d.level(0.59, 0.61) - a.level(0.59, 0.61),
            d.level(0.74, 0.76) - a.level(0.74, 0.76)
        );
    }
    for rate in [44100., 96000., 192000.] {
        let mut q = piano(rate);
        let (mut band_error, mut pitch_error) = (0f64, 0f64);
        let mut worst = (0, 0, 0., 0.);
        for k in 21..=108 {
            let f = p.scale()[(k - 21) as usize];
            let reference = note(&mut p, k, 68, 0.31, false, None);
            let host = note(&mut q, k, 68, 0.31, false, None);
            let (bands, cents) = compare_rates(&reference, &host, &f);
            for (i, (a, b)) in bands.into_iter().enumerate() {
                if (a - b).abs() > band_error {
                    band_error = (a - b).abs();
                    worst = (k, i, a, b);
                }
            }
            pitch_error = pitch_error.max(cents);
        }
        println!("rate {rate} max_band_error_dB {band_error:.2} max_pitch_error_cents {pitch_error:.3} worst (key,band,48k,host) {worst:.2?}");
    }
    let warm_start = Instant::now();
    let mut wet = ConcertPiano::new(RATE as f32);
    println!(
        "warm_construction_ms {:.3}",
        1000. * warm_start.elapsed().as_secs_f64()
    );
    println!(
        "pedalled_48_cpu_s_per_s {:.4}",
        (0..3).map(|_| passage(&mut wet)).fold(f64::INFINITY, f64::min)
    );
    if let Some(dir) = std::env::args_os().nth(1) {
        renders(std::path::Path::new(&dir))?;
    }
    Ok(())
}
