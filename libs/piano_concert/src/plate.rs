//! One simply-supported orthotropic plate supplies the driving-point mobility,
//! the forced radiation at each string pole, and the free body transients.
use crate::{scale::KeyScale, simd::Bank, unison::C64, ConcertConfig, BLOCK};
use std::f64::consts::{PI, TAU};
const WIDTH: f64 = 1.46;
const LENGTH: f64 = 2.14;
const SOUND: f64 = 343.;
const SCATTER_GAIN: f64 = 0.048;
const MODES: usize = 176;

struct Mode {
    m: usize,
    n: usize,
    hz: f64,
    loss: f64,
    ears: [C64; 2],
}
impl Mode {
    fn shape(&self, xy: [f64; 2]) -> f64 {
        (PI * self.m as f64 * xy[0]).sin() * (PI * self.n as f64 * xy[1]).sin()
    }
}
pub(crate) struct Plate {
    modes: Vec<Mode>,
    body: Bank,
    // Source shapes at all 88 bridge pins, reused for every partial.
    shapes: Vec<[f64; MODES]>,
    slopes: Vec<[f64; MODES]>,
    nominal_hf: Diffuser,
    hf: Diffuser,
}

fn mic_field(x: f64, y: f64, hz: f64, side: f64, c: &ConcertConfig) -> C64 {
    let source = [WIDTH * (x - 0.5), LENGTH * (y - 0.5), 0.];
    let mut field = C64::new(0., 0.);
    for (spacing, depth, height, gain) in [(0.48, -2.0, 1.35, 1.), (0.42, -0.22, 0.45, 0.28184)] {
        let mic = [side * spacing * c.stereo_width, depth, height];
        // Image in the lid plane through the treble rim. The opening changes
        // both incidence and the position of the mirrored source.
        let angle = 0.08 + 0.69 * c.lid_open;
        let normal = [angle.sin(), 0., angle.cos()];
        let distance = (source[0] - WIDTH * 0.5) * normal[0] - 0.18 * normal[2];
        for (image, weight) in [(0., 1.), (2. * distance, 0.62 - 0.24 * c.lid_open)] {
            let dx = mic[0] - source[0] + image * normal[0];
            let dy = mic[1] - source[1];
            let dz = mic[2] + image * normal[2];
            let r = (dx * dx + dy * dy + dz * dz).sqrt();
            field = field.add(C64::expj(-TAU * hz * r / SOUND).scale(gain * weight / r));
        }
    }
    field
}

impl Plate {
    pub fn new(keys: &[KeyScale; 88], rate: f64, c: &ConcertConfig) -> Self {
        let mut modes = Vec::new();
        // D_x, D_xy and D_y in N m for a ribbed spruce panel. Frequencies
        // follow its fourth-order bending operator; rim support sets the
        // lowest measured vibrational band.
        for m in 1..=24 {
            for n in 1..=36 {
                let u = (m as f64 / WIDTH).powi(2);
                let v = (n as f64 / LENGTH).powi(2);
                let bending = (175. * u * u + 240. * u * v + 720. * v * v).sqrt();
                modes.push(Mode {
                    m,
                    n,
                    hz: bending,
                    loss: 0.,
                    ears: [C64::new(0., 0.); 2],
                });
            }
        }
        modes.sort_by(|a, b| a.hz.total_cmp(&b.hz));
        modes.truncate(MODES);
        let (lo, hi) = (modes[0].hz, modes[MODES - 1].hz);
        let mut body = Bank::new(MODES);
        for (i, p) in modes.iter_mut().enumerate() {
            p.hz = (68f64.powi(2)
                + (3400f64.powi(2) - 68f64.powi(2)) * (p.hz * p.hz - lo * lo) / (hi * hi - lo * lo))
                .sqrt();
            p.loss = 26. + 0.13 * p.hz;
            // A blow through the key frame also sets the case in motion.
            // These low free modes lose less energy than a board driven
            // against the strings at the loaded bridge.
            let short_wave = (p.hz / 250.).powi(6);
            let case_loss = 12. + (p.loss - 12.) * short_wave / (1. + short_wave);
            // Integrate the signed normal velocities of the antinodes. Their
            // actual positions determine both distance attenuation and lag.
            for u in 0..p.m {
                for v in 0..p.n {
                    let x = (u as f64 + 0.5) / p.m as f64;
                    let y = (v as f64 + 0.5) / p.n as f64;
                    // The curved rim shortens the treble-side antinodes;
                    // adjacent lobes have different vibrating areas.
                    let area = 1. - 0.55 * x * y;
                    let weight = if (u + v) % 2 == 0 { area } else { -area };
                    for (ear, side) in p.ears.iter_mut().zip([-1., 1.]) {
                        *ear = ear.add(mic_field(x, y, p.hz, side, c).scale(weight / (p.m * p.n) as f64));
                    }
                }
            }
            let free_ears = if p.hz <= 210. {
                // Both capsules see the same long-wave case displacement.
                // Keep their pressure levels, referenced to its central phase.
                let center = p.ears[0].add(p.ears[1]);
                let axis = center.conj().scale(1. / center.abs2().sqrt().max(1e-30));
                p.ears.map(|ear| C64::new(ear.mul(axis).re, 0.))
            } else {
                p.ears
            };
            body.pole(i, p.hz, case_loss, rate, p.shape([0.49, 0.56]) / rate, free_ears);
        }
        let shapes = keys
            .iter()
            .map(|k| std::array::from_fn(|i| modes[i].shape(k.bridge)))
            .collect();
        let slopes = keys
            .iter()
            .map(|k| {
                std::array::from_fn(|i| {
                    let p = &modes[i];
                    (PI * p.m as f64 * k.bridge[0]).cos() * (PI * p.n as f64 * k.bridge[1]).sin()
                })
            })
            .collect();
        Self {
            slopes,
            nominal_hf: Diffuser::new(48000., c),
            modes,
            body,
            shapes,
            hf: Diffuser::new(rate, c),
        }
    }

    /// Mobility v/F = i omega / (M (omega_b² - omega² + 2 i sigma omega)).
    pub fn response(&self, key: &KeyScale, hz: f64) -> (C64, [C64; 2], [C64; 2]) {
        let w = TAU * hz;
        let mut y = C64::new(0., 0.);
        let mut ears = [y; 2];
        let mut rocking = ears;
        let index = (key.midi - 21) as usize;
        for ((p, &shape), &slope) in self
            .modes
            .iter()
            .zip(&self.shapes[index])
            .zip(&self.slopes[index])
        {
            let detune = ((TAU * p.hz).powi(2) - w * w) / w;
            let mobility =
                C64::new(2. * p.loss, detune).scale(1. / (4.2 * ((2. * p.loss).powi(2) + detune.powi(2))));
            y = y.add(mobility.scale(shape * shape));
            for (ear, gain) in rocking.iter_mut().zip(p.ears) {
                *ear = ear.add(mobility.mul(gain).scale(slope));
            }
            for (ear, gain) in ears.iter_mut().zip(p.ears) {
                *ear = ear.add(mobility.mul(gain).scale(shape));
            }
        }
        // The small patch directly under the bridge radiates in phase with
        // its local velocity. Unlike the standing waves, its displaced air
        // has no opposite antinode. Carry its propagation phase to each ear.
        for (i, side) in [-1., 1.].into_iter().enumerate() {
            let dx = WIDTH * (key.bridge[0] - 0.5) - side * 0.42 * self.hf.width as f64;
            let dy = LENGTH * (key.bridge[1] - 0.5) + 0.22;
            let distance = (dx * dx + dy * dy + 0.45f64.powi(2)).sqrt();
            let local = C64::expj(-w * distance / SOUND).scale(0.0015 / distance);
            ears[i] = ears[i].add(local);
            // Rocking tilts the bridge patch. Its pressure gradient has a
            // quadrature component proportional to the ray's lateral angle.
            rocking[i] = rocking[i].add(local.mul(C64::new(0.8, 1.4 * dx / distance)));
        }
        // Front and rear radiation cancel at long wavelengths. The air
        // enclosed by the rim reinforces the first plate bending band.
        let ratio = hz / 108.;
        let cavity = ratio * ratio / (1. - ratio * ratio).hypot(ratio / 1.15);
        let baffle = hz / hz.hypot(125.) * cavity;
        // The large panel becomes directional first. The smaller bays
        // between ribs continue to radiate into the upper midrange.
        let bay = 1. / ((1. + (hz / 3100.).powi(2)) * (1. + (hz / 6400.).powi(2)).sqrt());
        let rib = (hz / 1680.).powi(2);
        let bay = bay * (1. + 1.10 * rib / ((1. - rib).powi(2) + rib));
        let aperture = 0.49 / (1. + (hz / 345.).powi(2)) + 0.65 * (hz / hz.hypot(530.)).powi(2) * bay;
        let pressure = C64::new(0., 8000. * baffle * aperture);
        (y, ears.map(|v| v.mul(pressure)), rocking.map(|v| v.mul(pressure)))
    }
    pub fn diffuse_response(&self, hz: f64, loss: f64, rate: f64) -> [C64; 2] {
        self.hf.response(hz, loss, rate)
    }
    pub fn nominal_diffuse(&self, hz: f64, loss: f64) -> [C64; 2] {
        self.nominal_hf.response(hz, loss, 48000.)
    }
    pub fn impact(&mut self, key: u8, amplitude: f32) {
        // A velocity impulse starts each low mode at zero displacement.
        // Its first pressure sample is continuous in both capsules.
        for (i, mode) in self.modes.iter().enumerate().take_while(|(_, m)| m.hz <= 210.) {
            let shape = self.shapes[(key - 21) as usize][i];
            let weight = 0.34 + (mode.hz / 196.).powi(2);
            self.body.packs[i / 8].im[i % 8] += (shape * weight) as f32 * amplitude;
        }
    }
    pub fn render(&mut self, bridge: &[f32], action: &[f32], l: &mut [f32], r: &mut [f32]) {
        self.body.run::<true, false>(action, l, r, &mut [0.; BLOCK]);
        for ((&b, left), right) in bridge.iter().zip(l).zip(r) {
            let [a, z] = self.hf.tick(b);
            *left += a;
            *right += z;
        }
    }
    pub fn clear(&mut self) {
        self.body.clear();
        self.hf.clear();
    }
    pub fn flush(&mut self) {
        self.body.flush_quiet();
        for v in &mut self.hf.state {
            if v.abs() < 1e-24 {
                *v = 0.;
            }
        }
    }
}

pub(crate) struct Delay {
    buf: Vec<f32>,
    i: usize,
}
impl Delay {
    pub fn new(samples: usize) -> Self {
        Self {
            buf: vec![0.; samples.max(1)],
            i: 0,
        }
    }
    pub fn push(&mut self, v: f32) -> f32 {
        let old = self.buf[self.i];
        self.buf[self.i] = if v.abs() < 1e-25 { 0. } else { v };
        self.i += 1;
        if self.i == self.buf.len() {
            self.i = 0;
        }
        old
    }
    pub fn tap(&self, delay: usize) -> f32 {
        let index = if self.i >= delay {
            self.i - delay
        } else {
            self.buf.len() - (delay - self.i)
        };
        self.buf[index]
    }
    pub fn clear(&mut self) {
        self.buf.fill(0.);
        self.i = 0;
    }
}

struct Diffuser {
    coef: [f32; 4],
    state: [f32; 4],
    ap: [Delay; 4],
    taps: [Delay; 4],
    width: f32,
}
impl Diffuser {
    fn new(rate: f64, c: &ConcertConfig) -> Self {
        // Four scattering sites in metres from the board centre. The close
        // and main capsules receive a direct wave and a lid image each.
        let rays = [
            (-0.49, 0.53, -0.42, -0.22, 0.45, false, 0.),
            (-0.56, 0.63, 0.42, -0.22, 0.45, true, 0.),
            (0.12, 0.12, -0.48, -2., 1.35, false, 0.),
            (-0.57, 1.02, 0.48, -2., 1.35, true, 0.62),
        ];
        let delays = rays.map(|(mut x, y, mx, my, mz, image, rim)| {
            let mut z = 0.;
            if image {
                let (nx, nz) = (0.08 + 0.69 * c.lid_open).sin_cos();
                let d = (x - WIDTH * 0.5) * nx - 0.18 * nz;
                x -= 2. * d * nx;
                z -= 2. * d * nz;
            }
            (((x - mx * c.stereo_width).powi(2) + (y - my) * (y - my) + (z - mz) * (z - mz)).sqrt() + rim)
                / SOUND
        });
        Self {
            coef: [2400., 3600., 3600., 14000.].map(|f| (1. - (-TAU * f / rate).exp()) as f32),
            state: [0.; 4],
            ap: [0.73, 1.03, 1.37, 1.91].map(|s| Delay::new((rate * s / 1000.).round() as usize)),
            taps: delays.map(|s| Delay::new((rate * s).round() as usize)),
            width: c.stereo_width as f32,
        }
    }
    fn tick(&mut self, x: f32) -> [f32; 2] {
        self.state[0] += self.coef[0] * (x - self.state[0]);
        let mut y = x - self.state[0];
        for j in 1..4 {
            self.state[j] += self.coef[j] * (y - self.state[j]);
            y = self.state[j];
        }
        let mut out = [0.; 4];
        for (i, v) in out.iter_mut().enumerate() {
            let delay = &mut self.ap[i];
            let old = delay.buf[delay.i];
            let a = y - 0.62 * old;
            delay.push(a);
            y = old + 0.62 * a;
            *v = self.taps[i].push(y);
        }
        let mid = SCATTER_GAIN as f32 * (out[0] + out[1] + out[2] + out[3]);
        let side = SCATTER_GAIN as f32 * self.width * (out[0] - out[1] + out[2] - out[3]);
        [mid + side, mid - side]
    }
    fn clear(&mut self) {
        self.state = [0.; 4];
        for d in self.ap.iter_mut().chain(&mut self.taps) {
            d.clear();
        }
    }
}

impl Diffuser {
    fn response(&self, hz: f64, loss: f64, rate: f64) -> [C64; 2] {
        let w = -TAU * hz / rate;
        let phase = |samples: f64| C64::expj(w * samples).scale((loss * samples / rate).exp());
        let one = C64::new(1., 0.);
        let z = phase(1.);
        let low = |c: f32| C64::new(c as f64, 0.).div(one.sub(z.scale(1. - c as f64)));
        let mut h = one.sub(low(self.coef[0]));
        for &c in &self.coef[1..] {
            h = h.mul(low(c));
        }
        let mut ears = [C64::new(0., 0.); 2];
        for i in 0..4 {
            let delay = phase(self.ap[i].buf.len() as f64);
            h = h.mul(delay.add(one.scale(0.62)).div(one.add(delay.scale(0.62))));
            let tap = h.mul(phase(self.taps[i].buf.len() as f64));
            let side = if i % 2 == 0 { self.width } else { -self.width } as f64;
            ears[0] = ears[0].add(tap.scale(SCATTER_GAIN * (1. + side)));
            ears[1] = ears[1].add(tap.scale(SCATTER_GAIN * (1. - side)));
        }
        ears
    }
}
